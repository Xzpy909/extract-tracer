//! Decides which names and links from an archive are safe.

/// Folders in folders beyond this are not worth the memory that a hostile archive could use up.
const MAX_DEPTH: usize = 1000;

/// Splits a path from an archive into its parts. Returns None if it could lead out of the folder.
/// Names that are not possible on Windows get similar ones there.
pub(crate) fn parts(path: &str, windows: bool) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    // As in other programs, paths from the root are taken as if they started in the folder.
    for part in path.split('/').filter(|p| !matches!(*p, "" | ".")) {
        if part == ".." || part.contains('\0') || parts.len() == MAX_DEPTH {
            return None;
        }
        parts.push(if windows && !is_windows_name(part) {
            windows_name(part)
        } else {
            part.to_owned()
        });
    }
    Some(parts)
}

/// A path as one text, which needs less memory than its parts.
pub(crate) fn joined(parts: &[String]) -> String {
    parts.join("/")
}

/// Paths that can be the same on Windows and macOS have the same result here. Some others do too,
/// so this only says what to look at more closely.
pub(crate) fn folded(parts: &[String]) -> String {
    let mut path = joined(parts);
    if path.is_ascii() {
        path.make_ascii_lowercase();
        return path;
    }
    let fold = |c: char| c.to_uppercase().flat_map(char::to_lowercase);
    path.chars().flat_map(fold).collect()
}

fn is_windows_name(name: &str) -> bool {
    const RESERVED: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_uppercase();
    let is_numbered = ["COM", "LPT"].iter().any(|d| {
        stem.strip_prefix(d)
            .is_some_and(|n| n.chars().count() == 1 && n.contains(|c: char| c.is_numeric()))
    });
    !name.contains(|c: char| c < ' ' || "<>:\"|?*\\".contains(c))
        && !name.ends_with(['.', ' '])
        && !RESERVED.contains(&stem.as_str())
        && !is_numbered
}

/// The most similar name that Windows can have. The characters that it does not allow have wide
/// forms, which look nearly the same and keep different names different.
fn windows_name(name: &str) -> String {
    let wide = |c: char| match c {
        '<' => '＜',
        '>' => '＞',
        ':' => '：',
        '"' => '＂',
        '|' => '｜',
        '?' => '？',
        '*' => '＊',
        '\\' => '＼',
        // There are pictures of these.
        c if c < ' ' => char::from_u32(0x2400 + c as u32).unwrap_or('_'),
        c => c,
    };
    let mut new: String = name.chars().map(wide).collect();
    // Windows leaves these out at the end.
    match new.pop() {
        Some('.') => new.push('．'),
        Some(' ') => new.push('\u{3000}'),
        Some(c) => new.push(c),
        None => {}
    }
    if !is_windows_name(&new) {
        // Only the names of devices are left.
        new.insert(0, '_');
    }
    new
}

/// Whether a link in a folder of this depth stays inside the main folder.
///
/// `..` may only come at the start. The folder of the link has no links in its path, so this goes
/// up through real folders. After that, the path only goes down. It may go through other links of
/// the archive, for which the same is true. But `a/..` could lead anywhere if `a` is a link.
pub(crate) fn is_safe_target(target: &str, depth: usize, windows: bool) -> bool {
    if target.is_empty() || target.starts_with('/') {
        return false;
    }
    let mut up = 0;
    let mut goes_down = false;
    for part in target.split('/').filter(|p| !matches!(*p, "" | ".")) {
        if part == ".." {
            up += 1;
            if goes_down || up > depth {
                return false;
            }
        } else {
            goes_down = true;
            if part.contains('\0') || (windows && !is_windows_name(part)) {
                return false;
            }
        }
    }
    true
}

/// Another name for a file, as in `notes (2).txt`.
pub(crate) fn numbered(name: &str, n: u64) -> String {
    match name.rsplit_once('.') {
        Some((stem, ending)) if !stem.is_empty() => format!("{stem} ({n}).{ending}"),
        _ => format!("{name} ({n})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        let ok = |p, w| parts(p, w).map(|p| p.join("|"));
        assert_eq!(ok("a/./b//c", false).as_deref(), Some("a|b|c"));
        assert_eq!(ok("/etc/x", false).as_deref(), Some("etc|x"));
        let deep = "a/".repeat(1001);
        for p in ["..", "a/../../b", "a/..", "a\0b", &deep] {
            assert_eq!(ok(p, false), None);
        }
        for (p, new) in [
            ("C:/x", "C：|x"),
            ("a\\..\\b", "a＼..＼b"),
            ("x:stream", "x：stream"),
            ("nul", "_nul"),
            ("Con.txt", "_Con.txt"),
            ("a. ", "a.\u{3000}"),
            ("...", "..．"),
            (".. ", "..\u{3000}"),
            ("con ", "_con\u{3000}"),
            ("con.", "con．"),
            ("COM1", "_COM1"),
            ("lpt².x", "_lpt².x"),
            ("what?\n", "what？␊"),
        ] {
            assert_eq!(ok(p, false).unwrap(), p.replace('/', "|"));
            assert_eq!(ok(p, true).as_deref(), Some(new));
            assert!(new.split('|').all(is_windows_name), "{new}");
        }
        assert!(ok("Moonforge/com.txt", true).is_some());
    }

    #[test]
    fn targets() {
        for (t, depth, safe) in [
            ("b", 0, true),
            ("../b", 1, true),
            ("../b", 0, false),
            ("../../b", 1, false),
            (".././b/c", 1, true),
            ("a/../b", 5, false),
            ("/b", 3, false),
            ("", 0, false),
        ] {
            assert_eq!(is_safe_target(t, depth, false), safe, "{t}");
        }
        assert!(!is_safe_target("C:\\x", 3, true));
    }

    #[test]
    fn same_names() {
        let fold = |p| folded(&parts(p, false).unwrap());
        for (a, b) in [("A/Bc", "a/bC"), ("ČÍ/x", "čí/X"), ("ſ", "S"), ("ß", "SS")] {
            assert_eq!(fold(a), fold(b));
        }
        assert_ne!(fold("a/b"), fold("a b"));
    }

    #[test]
    fn other_names() {
        assert_eq!(numbered("notes.txt", 2), "notes (2).txt");
        assert_eq!(numbered("notes", 3), "notes (3)");
        assert_eq!(numbered(".profile", 2), ".profile (2)");
    }
}
