//! Writes the files of an archive to a folder, without ever writing outside of it.
//!
//! This is what archive-tracer and taf-tracer have in common. They read archives, and pass each
//! entry with its data to an [`Extractor`]. Programs use it through those two.
//!
//! Two things could lead out of the folder: names such as `../x`, and links. Names are checked
//! part by part. Links of the archive are only made at the very end, so that no file can be
//! written through them, and no other links are followed either.

mod details;
mod extractor;
mod names;
mod parallel;

pub use extractor::Extractor;

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

/// What an [`Item`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A file with data.
    File,
    /// A folder.
    Directory,
    /// A link to a path, relative to the folder of the link.
    Symlink,
    /// Another name for a file that comes earlier in the archive.
    HardLink,
    /// The same data as a file that comes earlier in the archive.
    Copy,
    /// Something that cannot be unpacked, such as a device.
    Other,
}

/// What to set for a file or folder on the disk. What a system does not have is ignored there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Details {
    /// When it was modified.
    pub modified: Option<SystemTime>,
    /// When it was made. Only Windows has this.
    pub created: Option<SystemTime>,
    /// The permissions as in Unix. Only the bits `0o777` are used.
    pub mode: Option<u32>,
    /// Whether Windows hides it.
    pub hidden: bool,
    /// Whether Windows protects it from changes.
    pub read_only: bool,
}

/// An entry of an archive.
pub trait Item: Clone + Sync {
    /// The path as the archive has it, with `/` between its parts. It does not have to be safe.
    fn path(&self) -> &str;
    /// What it is.
    fn kind(&self) -> Kind;
    /// Where a link points to, or the path in the archive of the file that this is a copy of.
    fn link_target(&self) -> Option<&str>;
    /// The times and the like.
    fn details(&self) -> Details;
}

/// What to do if there is something else already where a file should go.
///
/// This is only about what was there before. If an archive has the same path twice, the later
/// entry replaces the other one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Existing {
    /// This is an error.
    #[default]
    Fail,
    /// Keep the old file, and leave out the new one.
    Skip,
    /// Replace the old file once the new one is complete. A folder is never replaced, so then this
    /// is an error.
    Replace,
    /// Give the new file another name, as in `notes (2).txt`.
    KeepBoth,
}

/// Stops extracting from another thread. All clones of it belong together.
///
/// The file that is being written is removed, and all those that are complete stay.
#[derive(Clone, Debug, Default)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    /// Stops as soon as possible. This cannot be taken back.
    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Whether [`stop`](Self::stop) was called.
    pub fn is_stopped(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Settings for extracting.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct ExtractOptions {
    /// What to do with files that were in the folder before. By default, they are an error.
    pub existing: Existing,
    /// Whether to go on after a file that cannot be unpacked or written. All of these are in
    /// [`ExtractReport::failed`] then. Otherwise the first one ends it with an error.
    pub keep_going: bool,
    /// Can stop it.
    pub stop: Stop,
    /// The mark that Windows gave to the archive because it is a download, which is what its stream
    /// `Zone.Identifier` contains. All files get it too, so that Windows warns before it runs one
    /// of them. Other systems ignore this.
    pub mark: Option<Arc<[u8]>>,
}

impl ExtractOptions {
    /// Sets [`existing`](Self::existing).
    pub fn existing(mut self, existing: Existing) -> Self {
        self.existing = existing;
        self
    }

    /// Replaces files that were in the folder before, or makes them an error.
    pub fn overwrite(self, yes: bool) -> Self {
        self.existing(if yes {
            Existing::Replace
        } else {
            Existing::Fail
        })
    }

    /// Sets [`keep_going`](Self::keep_going).
    pub fn keep_going(mut self, yes: bool) -> Self {
        self.keep_going = yes;
        self
    }

    /// Sets [`stop`](Self::stop).
    pub fn stop(mut self, stop: Stop) -> Self {
        self.stop = stop;
        self
    }

    /// Sets [`mark`](Self::mark).
    pub fn mark(mut self, mark: Option<Arc<[u8]>>) -> Self {
        self.mark = mark;
        self
    }
}

/// Makes decisions while extracting, and gets to know how far it is. `T` is an entry.
///
/// All of this is called in the thread that extracts. It waits until the function returns, so this
/// is also the way to make a pause, or to ask someone.
pub trait ExtractHandler<T> {
    /// Whether to unpack this entry. By default, all are.
    fn wanted(&mut self, _entry: &T) -> bool {
        true
    }

    /// What to do when there is something at `path` already, where this entry should go. With
    /// None, which is the default, [`ExtractOptions::existing`] decides.
    fn exists(&mut self, _entry: &T, _path: &Path) -> Option<Existing> {
        None
    }

    /// Called again and again with how many bytes of this entry were unpacked since the last time.
    fn progress(&mut self, _entry: &T, _bytes: u64) {}
}

/// Unpacks everything for which the function returns true.
impl<T, F: FnMut(&T) -> bool> ExtractHandler<T> for F {
    fn wanted(&mut self, entry: &T) -> bool {
        self(entry)
    }
}

/// Why something was left out of an archive, or of the folder that it is unpacked to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SkipReason {
    /// The name could lead out of the folder.
    UnsafePath,
    /// The link points out of the folder.
    UnsafeLink,
    /// The file that this is another name or a copy of was not unpacked.
    MissingTarget,
    /// Something is there already, and [`Existing::Skip`] was chosen.
    Exists,
    /// Another entry of the archive has this name on this system, for example because it does not
    /// tell upper and lower case apart.
    NameTaken,
    /// The system does not allow making links here.
    LinkRefused,
    /// The name, or the target of a link, is not valid Unicode text.
    InvalidName,
    /// It is a device or something else that is not a file, a folder or a link.
    NotAFile,
    /// It could not be opened, for example because it belongs to someone else.
    Unreadable,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SkipReason::UnsafePath => "the path is not safe",
            SkipReason::UnsafeLink => "the link points out of the folder",
            SkipReason::MissingTarget => "the file that it refers to was not unpacked",
            SkipReason::Exists => "it exists already",
            SkipReason::NameTaken => "another entry has the same name on this system",
            SkipReason::LinkRefused => "the system does not allow links here",
            SkipReason::InvalidName => "the name is not valid text",
            SkipReason::NotAFile => "it is not a file, a folder or a link",
            SkipReason::Unreadable => "it cannot be opened",
        })
    }
}

/// What was done. `E` is the error of the library that reads the archive.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use = "entries that were left out are only reported here"]
#[non_exhaustive]
pub struct ExtractReport<E> {
    /// How many files were written.
    pub files: u64,
    /// How large they are together, in bytes.
    pub bytes: u64,
    /// The paths of entries that were left out, as the archive has them.
    pub skipped: Vec<(String, SkipReason)>,
    /// The paths of entries that could not be unpacked or written. This is only used with
    /// [`ExtractOptions::keep_going`].
    pub failed: Vec<(String, E)>,
    /// Why the rest of the archive could not be read, if that is so. What comes after this place
    /// is in none of the lists. This is only used with [`ExtractOptions::keep_going`].
    pub ended_early: Option<E>,
    /// Whether [`Stop`] ended it before everything was unpacked.
    pub stopped: bool,
}

impl<E> ExtractReport<E> {
    /// Whether everything that was wanted is there now.
    pub fn is_complete(&self) -> bool {
        self.skipped.is_empty()
            && self.failed.is_empty()
            && self.ended_early.is_none()
            && !self.stopped
    }
}

impl<E> Default for ExtractReport<E> {
    fn default() -> Self {
        ExtractReport {
            files: 0,
            bytes: 0,
            skipped: Vec::new(),
            failed: Vec::new(),
            ended_early: None,
            stopped: false,
        }
    }
}
