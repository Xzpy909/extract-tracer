use super::*;
use crate::Stop;
use std::time::{Duration, SystemTime};

#[derive(Clone, Debug)]
struct Entry {
    path: String,
    kind: Kind,
    target: String,
    data: Vec<u8>,
    /// Whether the data is damaged behind this.
    is_damaged: bool,
    details: Details,
}

impl Item for Entry {
    fn path(&self) -> &str {
        &self.path
    }

    fn kind(&self) -> Kind {
        self.kind
    }

    fn link_target(&self) -> Option<&str> {
        Some(&self.target)
    }

    fn details(&self) -> Details {
        self.details
    }
}

fn entry(path: &str, kind: Kind, target: &str, data: &[u8]) -> Entry {
    Entry {
        path: path.into(),
        kind,
        target: target.into(),
        data: data.into(),
        is_damaged: false,
        details: Details::default(),
    }
}

fn file(path: &str, data: impl AsRef<[u8]>) -> Entry {
    entry(path, Kind::File, "", data.as_ref())
}

fn damaged(path: &str, data: impl AsRef<[u8]>) -> Entry {
    Entry {
        is_damaged: true,
        ..file(path, data)
    }
}

fn link(path: &str, target: &str) -> Entry {
    entry(path, Kind::Symlink, target, b"")
}

struct Data<'a>(&'a [u8], bool);

impl Read for Data<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(out)?;
        if n == 0 && self.1 {
            return Err(io::Error::other("damaged"));
        }
        Ok(n)
    }
}

type Report = ExtractReport<io::Error>;

fn run(
    mut x: Extractor<Entry, io::Error>,
    entries: &[Entry],
    handler: &mut dyn ExtractHandler<Entry>,
) -> io::Result<Report> {
    let result = entries
        .iter()
        .try_for_each(|e| x.entry(e, &mut Data(&e.data, e.is_damaged), handler));
    x.finish(result, handler)
}

fn extract(out: &Path, options: &ExtractOptions, entries: &[Entry]) -> io::Result<Report> {
    run(Extractor::new(out, options)?, entries, &mut |_: &Entry| {
        true
    })
}

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("extract-tracer-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("out")).unwrap();
        fs::write(path.join("secret"), "untouched").unwrap();
        Folder(path)
    }

    fn out(&self) -> PathBuf {
        self.0.join("out")
    }

    fn read(&self, name: &str) -> String {
        String::from_utf8(fs::read(self.out().join(name)).unwrap()).unwrap()
    }

    /// The names in `out`, to see that nothing is left over.
    fn names(&self) -> Vec<String> {
        let items = fs::read_dir(self.out()).unwrap();
        let mut names: Vec<_> = items
            .map(|i| i.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Whether this tells upper and lower case apart, as on Linux.
    fn has_case(&self) -> bool {
        !self.0.join("SECRET").exists()
    }

    /// Checks that nothing changed outside of `out`.
    fn check(&self) {
        assert_eq!(fs::read_dir(&self.0).unwrap().count(), 2);
        assert_eq!(fs::read(self.0.join("secret")).unwrap(), b"untouched");
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn options() -> ExtractOptions {
    ExtractOptions::default()
}

/// Larger than what is held back.
fn large() -> Vec<u8> {
    (0..SMALL * 3 + 5).map(|i| (i / 7) as u8).collect()
}

#[test]
fn stays_in_the_folder() {
    let folder = Folder::new("stays");
    let entries = [
        file("../secret", "1"),
        file("a/../../secret", "2"),
        file("/good", "3"),
        file("..", "4"),
        link("up", ".."),
        // Through the link, this would be outside.
        file("up/secret", "5"),
        link("far", "/etc"),
        entry("name", Kind::HardLink, "../secret", b""),
        entry("copy", Kind::Copy, "../secret", b""),
        entry("device", Kind::Other, "", b""),
    ];
    let report = extract(&folder.out(), &options().overwrite(true), &entries).unwrap();
    folder.check();
    assert_eq!(folder.read("good"), "3");
    assert_eq!(folder.read("up/secret"), "5");
    assert_eq!(folder.names(), ["good", "up"]);
    let skipped: HashSet<_> = report.skipped.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(
        skipped,
        HashSet::from([
            "../secret",
            "a/../../secret",
            "..",
            "up",
            "far",
            "name",
            "copy",
            "device"
        ])
    );
    assert!(!report.is_complete());
}

#[cfg(unix)]
#[test]
fn does_not_follow_links_that_were_there() {
    let folder = Folder::new("links");
    std::os::unix::fs::symlink("..", folder.out().join("up")).unwrap();
    std::os::unix::fs::symlink("../secret", folder.out().join("x")).unwrap();
    let entries = [file("up/secret", "1"), file("x", "2")];
    let report = extract(&folder.out(), &options().overwrite(true), &entries).unwrap();
    folder.check();
    assert_eq!(report.skipped.len(), 1);
    // The link itself was replaced.
    assert_eq!(folder.read("x"), "2");
    assert_eq!(folder.names(), ["up", "x"]);
}

#[test]
fn same_path_twice() {
    let folder = Folder::new("twice");
    let entries = [
        file("a", "1"),
        file("a", "23"),
        link("b", "a"),
        file("b", "4"),
    ];
    let report = extract(&folder.out(), &options(), &entries).unwrap();
    assert!(report.is_complete());
    assert_eq!(
        (folder.read("a"), folder.read("b")),
        ("23".into(), "4".into())
    );
    assert_eq!(folder.names(), ["a", "b"]);
    // A file cannot be a folder too.
    let entries = [file("c", "1"), file("c/d", "2"), file("e", "3")];
    assert!(extract(&folder.out(), &options(), &entries).is_err());
    // What came before the error was written.
    assert_eq!(folder.read("c"), "1");
    folder.check();
}

#[test]
fn old_files_stay_until_the_new_ones_are_complete() {
    for (name, data) in [("small", b"new".to_vec()), ("large", large())] {
        let folder = Folder::new(&format!("stay-{name}"));
        fs::write(folder.out().join("notes"), "mine").unwrap();
        let bad = [damaged("notes", &data)];
        let replace = options().overwrite(true);
        assert!(extract(&folder.out(), &replace, &bad).is_err());
        assert_eq!(folder.read("notes"), "mine");
        assert_eq!(folder.names(), ["notes"]);
        let good = [file("notes", &data)];
        let report = extract(&folder.out(), &replace, &good).unwrap();
        assert_eq!((report.files, report.bytes), (1, data.len() as u64));
        assert!(fs::read(folder.out().join("notes")).unwrap() == data);
        assert_eq!(folder.names(), ["notes"]);
    }
}

#[test]
fn read_only_files_are_replaced() {
    let folder = Folder::new("read-only");
    let path = folder.out().join("notes");
    let mut e = file("notes", "1");
    e.details.read_only = true;
    e.details.hidden = true;
    e.details.mode = Some(0o444);
    let _ = extract(&folder.out(), &options(), &[e.clone()]).unwrap();
    assert!(fs::metadata(&path).unwrap().permissions().readonly());
    e.data = b"2".into();
    let _ = extract(&folder.out(), &options().overwrite(true), &[e]).unwrap();
    assert_eq!(folder.read("notes"), "2");
    assert_eq!(folder.names(), ["notes"]);
}

#[test]
fn files_that_exist() {
    let folder = Folder::new("exist");
    let start = || {
        fs::remove_dir_all(folder.out()).unwrap();
        fs::create_dir_all(folder.out().join("dir")).unwrap();
        fs::write(folder.out().join("a.txt"), "mine").unwrap();
        fs::write(folder.out().join("a (2).txt"), "mine too").unwrap();
    };
    let entries = [
        file("a.txt", "1"),
        file("a (3).txt", "2"),
        file("dir", "3"),
        file("b", "4"),
    ];
    start();
    assert!(extract(&folder.out(), &options(), &entries).is_err());
    assert_eq!(folder.read("a.txt"), "mine");

    start();
    let skip = options().existing(Existing::Skip);
    let report = extract(&folder.out(), &skip, &entries).unwrap();
    let skipped = |p: &str| (p.to_owned(), SkipReason::Exists);
    assert_eq!(report.skipped, [skipped("a.txt"), skipped("dir")]);
    assert_eq!(folder.read("a.txt"), "mine");
    assert_eq!(folder.read("b"), "4");

    // Folders are never replaced.
    start();
    let replace = options().overwrite(true).keep_going(true);
    let report = extract(&folder.out(), &replace, &entries).unwrap();
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, "dir");
    assert_eq!(folder.read("a.txt"), "1");

    // A name that was made up can be that of another entry.
    start();
    let both = options().existing(Existing::KeepBoth);
    let report = extract(&folder.out(), &both, &entries).unwrap();
    assert_eq!(report.files, 4);
    let expected = [
        ("a.txt", "mine"),
        ("a (2).txt", "mine too"),
        ("a (3).txt", "1"),
        ("a (3) (2).txt", "2"),
        ("dir (2)", "3"),
        ("b", "4"),
    ];
    for (name, data) in expected {
        assert_eq!(folder.read(name), data, "{name}");
    }
    assert_eq!(folder.names().len(), expected.len() + 1);
}

/// A handler that answers from a list, and adds up the progress.
struct Asked {
    answers: Vec<Option<Existing>>,
    paths: Vec<PathBuf>,
    bytes: u64,
    /// Stops after so many bytes.
    stop: Option<(u64, Stop)>,
}

impl Asked {
    fn new(answers: &[Option<Existing>]) -> Self {
        Asked {
            answers: answers.iter().rev().copied().collect(),
            paths: Vec::new(),
            bytes: 0,
            stop: None,
        }
    }
}

impl ExtractHandler<Entry> for Asked {
    fn exists(&mut self, _: &Entry, path: &Path) -> Option<Existing> {
        self.paths.push(path.to_owned());
        self.answers.pop().unwrap()
    }

    fn progress(&mut self, _: &Entry, bytes: u64) {
        self.bytes += bytes;
        if let Some((_, stop)) = self.stop.as_ref().filter(|(n, _)| self.bytes >= *n) {
            stop.stop();
        }
    }
}

#[test]
fn asks_about_each_file() {
    let folder = Folder::new("asks");
    for name in ["a", "b", "c", "d"] {
        fs::write(folder.out().join(name), "mine").unwrap();
    }
    let entries = [
        file("a", "1"),
        file("b", "2"),
        file("new", large()),
        file("c", "3"),
        // Only the first one is a question.
        file("c", "4"),
        file("d", "5"),
    ];
    let mut handler = Asked::new(&[
        Some(Existing::Replace),
        None,
        Some(Existing::KeepBoth),
        Some(Existing::Skip),
    ]);
    let x = Extractor::new(folder.out(), &options().existing(Existing::Skip)).unwrap();
    let report = run(x, &entries, &mut handler).unwrap();
    assert_eq!(
        handler.paths,
        ["a", "b", "c", "d"].map(|n| folder.out().join(n))
    );
    let skipped = |p: &str| (p.to_owned(), SkipReason::Exists);
    assert_eq!(report.skipped, [skipped("b"), skipped("d")]);
    assert_eq!(folder.read("a"), "1");
    assert_eq!(folder.read("b"), "mine");
    assert_eq!(folder.read("c"), "mine");
    assert_eq!(folder.read("c (2)"), "4");
    assert_eq!(handler.bytes, 3 + large().len() as u64);
}

#[test]
fn goes_on_after_errors() {
    let folder = Folder::new("goes-on");
    fs::write(folder.out().join("old"), "mine").unwrap();
    let entries = [
        file("a", "1"),
        damaged("b", "2"),
        damaged("large", large()),
        damaged("old", "3"),
        // This needs a folder where a file is.
        file("a/x", "4"),
        entry("other", Kind::HardLink, "b", b""),
        file("c", "5"),
    ];
    let keep_going = options().overwrite(true).keep_going(true);
    let report = extract(&folder.out(), &keep_going, &entries).unwrap();
    let failed: Vec<_> = report.failed.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(failed, ["b", "large", "old", "a/x"]);
    assert_eq!(
        report.skipped,
        [("other".to_owned(), SkipReason::MissingTarget)]
    );
    assert_eq!((report.files, report.bytes), (2, 2));
    assert_eq!(folder.read("old"), "mine");
    assert_eq!(folder.names(), ["a", "c", "old"]);

    // Without that, the first error ends it.
    let folder = Folder::new("ends");
    assert!(extract(&folder.out(), &options(), &entries).is_err());
    assert_eq!(folder.names(), ["a"]);

    // The archive itself can end too early.
    let folder = Folder::new("early");
    for is_kept in [false, true] {
        let options = options().overwrite(true).keep_going(is_kept);
        let mut x = Extractor::new(folder.out(), &options).unwrap();
        let mut all = |_: &Entry| true;
        x.entry(&entries[0], &mut &b"1"[..], &mut all).unwrap();
        let result = x.finish(Err(io::Error::other("cut off")), &mut all);
        assert_eq!(result.is_ok(), is_kept);
        assert_eq!(folder.read("a"), "1");
        if let Ok(report) = result {
            assert!(report.ended_early.is_some() && !report.is_complete());
        }
    }
}

#[test]
fn stops() {
    let folder = Folder::new("stops");
    fs::write(folder.out().join("large"), "mine").unwrap();
    let entries = [
        file("a", "1"),
        file("large", large()),
        file("b", "2"),
        link("c", "a"),
    ];
    // While the first part is read, and while the rest is.
    for after in [10, SMALL as u64 * 2] {
        let stop = Stop::default();
        let options = options().overwrite(true).stop(stop.clone());
        let mut handler = Asked::new(&[None, None]);
        handler.stop = Some((after, stop));
        let x = Extractor::new(folder.out(), &options).unwrap();
        let report = run(x, &entries, &mut handler).unwrap();
        assert!(report.stopped && !report.is_complete());
        assert_eq!((report.files, report.failed.len()), (1, 0));
        assert_eq!(folder.read("large"), "mine");
        assert_eq!(folder.names(), ["a", "large"]);
    }
}

#[test]
fn copies_and_other_names() {
    let folder = Folder::new("copies");
    fs::write(folder.out().join("a"), "mine").unwrap();
    fs::write(folder.out().join("name"), "old").unwrap();
    let mut entries = [
        entry("name", Kind::HardLink, "a", b""),
        entry("copy", Kind::Copy, "a", b""),
        file("a", "1"),
        file("b", large()),
        entry("copy of b", Kind::Copy, "b", b""),
    ];
    let mut handler = Asked::new(&[Some(Existing::KeepBoth), Some(Existing::Replace)]);
    let x = Extractor::new(folder.out(), &options()).unwrap();
    let report = run(x, &entries, &mut handler).unwrap();
    assert!(report.is_complete());
    assert_eq!(report.files, 5);
    // They belong to the new file, whatever its name is now.
    assert_eq!(folder.read("a"), "mine");
    for name in ["a (2)", "name", "copy"] {
        assert_eq!(folder.read(name), "1", "{name}");
    }
    assert!(fs::read(folder.out().join("copy of b")).unwrap() == large());
    assert_eq!(folder.names().len(), 6);

    // The same again, when the names belong to one file already.
    entries.rotate_left(1);
    let _ = extract(&folder.out(), &options().overwrite(true), &entries).unwrap();
    assert_eq!(folder.read("name"), "1");
    assert_eq!(folder.names().len(), 6);
}

#[test]
fn data_that_is_used_again() {
    for data in [b"1".to_vec(), large()] {
        let folder = Folder::new(&format!("again-{}", data.len()));
        let mut all = |_: &Entry| true;
        let mut x = Extractor::<_, io::Error>::new(folder.out(), &options()).unwrap();
        x.keep_data(true);
        x.entry(&file("a", ""), &mut &data[..], &mut all).unwrap();
        assert!(x.has_data());
        x.entry_again(&file("b", ""), &mut all).unwrap();
        x.keep_data(false);
        x.entry_again(&file("c", ""), &mut all).unwrap();
        assert!(!x.has_data());
        let report = x.finish(Ok(()), &mut all).unwrap();
        assert_eq!((report.files, report.bytes), (3, 3 * data.len() as u64));
        for name in ["a", "b", "c"] {
            assert!(fs::read(folder.out().join(name)).unwrap() == data);
        }
    }
}

#[test]
fn many_small_files() {
    let folder = Folder::new("many");
    let entries: Vec<_> = (0..1500)
        .map(|i| file(&format!("{}/{i}", i % 7), i.to_string()))
        .collect();
    let report = extract(&folder.out(), &options(), &entries).unwrap();
    assert_eq!(report.files, 1500);
    assert_eq!(folder.read("3/1200"), "1200");
}

#[test]
fn times() {
    let folder = Folder::new("times");
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let mut entries = [
        entry("sub", Kind::Directory, "", b""),
        file("sub/a", "1"),
        file("sub/b", large()),
    ];
    for e in &mut entries {
        e.details.modified = Some(time);
    }
    let _ = extract(&folder.out(), &options(), &entries).unwrap();
    for name in ["sub", "sub/a", "sub/b"] {
        let m = fs::metadata(folder.out().join(name)).unwrap();
        assert_eq!(m.modified().unwrap(), time, "{name}");
    }
}

#[test]
fn names_that_differ_in_case() {
    let entries = [
        file("Readme", "1"),
        file("README", "2"),
        file("Sub/x", "3"),
        file("sub/X", "4"),
        file("readme/y", "5"),
        link("sub/x", "z"),
        link("ReadMe", "Sub"),
    ];
    for overwrite in [false, true] {
        let folder = Folder::new(&format!("case-{overwrite}"));
        let report = extract(&folder.out(), &options().overwrite(overwrite), &entries).unwrap();
        folder.check();
        assert_eq!(folder.read("Readme"), "1");
        assert_eq!(folder.read("Sub/x"), "3");
        if folder.has_case() {
            assert_eq!(report.files, 5);
            assert_eq!(folder.read("README"), "2");
            continue;
        }
        assert_eq!(report.files, 2);
        let skipped: Vec<_> = report.skipped.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(skipped, ["README", "sub/X", "readme/y", "sub/x", "ReadMe"]);
        assert!(report.skipped.iter().all(|s| s.1 == SkipReason::NameTaken));
    }
}

/// A file from before, not from the archive, is replaced if that is wanted, in any spelling.
#[test]
fn other_case_from_before() {
    let folder = Folder::new("before");
    fs::write(folder.out().join("NOTES"), "mine").unwrap();
    let entries = [file("notes", "1")];
    let result = extract(&folder.out(), &options(), &entries);
    assert_eq!(result.is_ok(), folder.has_case());
    let report = extract(&folder.out(), &options().overwrite(true), &entries).unwrap();
    assert!(report.is_complete());
    assert_eq!(folder.read("notes"), "1");
}

#[test]
fn links_that_are_refused() {
    let folder = Folder::new("refused");
    fs::write(folder.out().join("old"), "mine").unwrap();
    let mut x = Extractor::new(folder.out(), &options().overwrite(true)).unwrap();
    x.symlink = |_, _| Err(io::ErrorKind::PermissionDenied.into());
    let entries = [link("a", "b"), link("old", "b"), file("b", "1")];
    let report = run(x, &entries, &mut |_: &Entry| true).unwrap();
    let refused = |p: &str| (p.to_owned(), SkipReason::LinkRefused);
    assert_eq!(report.skipped, [refused("a"), refused("old")]);
    assert_eq!(folder.read("b"), "1");
    assert_eq!(folder.read("old"), "mine");
    assert_eq!(folder.names(), ["b", "old"]);
}

/// Looks at the folder while a file is written.
struct Looks<'a>(&'a Folder, Vec<Vec<String>>);

impl ExtractHandler<Entry> for Looks<'_> {
    fn progress(&mut self, _: &Entry, _: u64) {
        self.1.push(self.0.names());
    }
}

#[test]
fn large_files_get_their_name_at_the_end() {
    let folder = Folder::new("part");
    let mut looks = Looks(&folder, Vec::new());
    let x = Extractor::new(folder.out(), &options()).unwrap();
    let report = run(x, &[file("large", large())], &mut looks).unwrap();
    assert!(report.is_complete());
    let seen: HashSet<_> = looks.1.into_iter().flatten().collect();
    assert_eq!(seen, HashSet::from(["large.part".to_owned()]));
    assert_eq!(folder.names(), ["large"]);
    assert_eq!(fs::read(folder.out().join("large")).unwrap(), large());

    // What has the name of the unfinished file stays.
    let folder = Folder::new("part-taken");
    fs::write(folder.out().join("large.part"), "mine").unwrap();
    let report = extract(&folder.out(), &options(), &[file("large", large())]).unwrap();
    assert!(report.is_complete());
    assert_eq!(folder.names(), ["large", "large.part"]);
    assert_eq!(folder.read("large.part"), "mine");
}

#[test]
fn names_that_windows_does_not_allow() {
    let folder = Folder::new("windows-names");
    let mut x = Extractor::new(folder.out(), &options()).unwrap();
    x.windows = true;
    let entries = [
        file("Track 1: Harbor", "1"),
        file("what?", "2"),
        file("con.txt", "3"),
        // This is what the one before is called now.
        file("_con.txt", "4"),
        file("_nul", "5"),
        file("nul", "6"),
        // The same path again is still the same file.
        file("what?", "7"),
        entry("other", Kind::HardLink, "what?", b""),
        file("../x", "8"),
    ];
    let report = run(x, &entries, &mut |_: &Entry| true).unwrap();
    folder.check();
    assert_eq!(
        report.skipped,
        [
            ("_con.txt".to_owned(), SkipReason::NameTaken),
            ("nul".to_owned(), SkipReason::NameTaken),
            ("../x".to_owned(), SkipReason::UnsafePath),
        ]
    );
    let names = ["Track 1： Harbor", "_con.txt", "_nul", "other", "what？"];
    assert_eq!(folder.names(), names);
    for (name, data) in names.iter().zip(["1", "3", "5", "7", "7"]) {
        assert_eq!(folder.read(name), data);
    }
}

#[cfg(windows)]
#[test]
fn files_get_the_mark_of_the_archive() {
    let folder = Folder::new("mark");
    let mark = b"[ZoneTransfer]\r\nZoneId=3\r\n";
    let details = Details {
        modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000)),
        read_only: true,
        ..Details::default()
    };
    let small = Entry {
        details,
        ..file("small", "1")
    };
    let options = options().mark(Some(mark[..].into()));
    let report = extract(&folder.out(), &options, &[small, file("large", large())]).unwrap();
    assert!(report.is_complete());
    for name in ["small", "large"] {
        let stream = folder.out().join(format!("{name}:Zone.Identifier"));
        assert_eq!(fs::read(stream).unwrap(), mark);
    }
    let small = fs::metadata(folder.out().join("small")).unwrap();
    assert_eq!(small.modified().ok(), details.modified);
    let mut permissions = small.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(folder.out().join("small"), permissions).unwrap();
}
