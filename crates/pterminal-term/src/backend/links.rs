//! Link detection: URL and file-path matching under the pointer, the
//! existence check that turns a loose path match into a real hover target,
//! and the Ctrl+click hand-off (`open::that` for URLs, an editor-tab
//! request for files).
//!
//! Reads the live `Term` grid (already locked by the facade) through
//! alacritty's regex search; owns the two compiled regexes, the spawn cwd
//! relative paths resolve against, and the pending file-open request.
//! Knows nothing about the PTY transport or the render snapshot — it
//! returns a [`LinkHover`] and the facade decides where that lands.

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Boundary, Column, Direction, Line, Point};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};
use alacritty_terminal::term::Term;
use std::ops::Index;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub enum LinkAction {
    Clear,
    Hover,
    Open,
}

/// What the pointer is over, as the facade records it on the snapshot:
/// the matched grid range (for the underline) plus its resolved target.
pub(super) enum LinkHover {
    Url { range: Match, url: String },
    /// pTerminal delta (Ctrl+click file paths): an EXISTING file, resolved
    /// to an absolute path.
    File { range: Match, path: PathBuf },
}

pub(super) struct LinkDetector {
    url_regex: RegexSearch,
    /// pTerminal delta (Ctrl+click file paths): candidate file-path matcher.
    /// A match only becomes a hover target if the file EXISTS on disk —
    /// see [`Self::hover_at`].
    path_regex: RegexSearch,
    /// Quoted text, the one place a path may contain spaces.
    quoted_regex: RegexSearch,
    /// The directory this terminal's child was spawned in — relative path
    /// matches resolve against it. The child's LIVE cwd isn't tracked
    /// (ponytail: spawn cwd covers repo-rooted compiler/agent output).
    spawn_cwd: Option<PathBuf>,
    /// Set by a Ctrl+click on an existing file path; drained by
    /// [`Self::take_file_open_request`] via `TabTerm::ui`, which turns it
    /// into an editor tab.
    file_open_request: Option<PathBuf>,
}

impl LinkDetector {
    pub(super) fn new(spawn_cwd: Option<PathBuf>) -> Self {
        let url_regex = RegexSearch::new(r#"(ipfs:|ipns:|magnet:|mailto:|gemini://|gopher://|https://|http://|news:|file://|git://|ssh:|ftp://)[^\u{0000}-\u{001F}\u{007F}-\u{009F}<>"\s{-}\^⟨⟩`]+"#).unwrap();

        // Candidate file paths: optional drive letter, at least one dir
        // separator, a dot-extension, optional `:line:column` suffix. No
        // spaces (see `quoted_regex`). Brackets and `@+$` occur in web
        // projects (`app/[id]/page.tsx`, `node_modules/@types/…`).
        // Deliberately loose — the existence check at hover time is the
        // real filter.
        // `~` in the tail too: Windows 8.3 short names (`C:\Users\RUNNER~1\...`)
        // are real paths — caught live by the CI runner's temp dir.
        let path_regex = RegexSearch::new(
            r#"([A-Za-z]:)?[\w.~@+$()\[\]-]*[\\/][\w\\/.~@+$()\[\]-]+\.[A-Za-z0-9]+(:\d+){0,2}"#,
        )
        .unwrap();
        let quoted_regex = RegexSearch::new(r#""[^"]+"|'[^']+'|`[^`]+`"#).unwrap();

        Self {
            url_regex,
            path_regex,
            quoted_regex,
            spawn_cwd,
            file_open_request: None,
        }
    }

    /// The link under `point`, if any: one the program declared (OSC 8), a
    /// URL, else an existing file.
    ///
    /// pTerminal perf delta: the matched text is extracted here, at hover
    /// time, from the LIVE grid (upstream walked the cloned grid at click
    /// time — the snapshot no longer carries the full grid to walk).
    ///
    /// `&mut self` because `RegexSearch` searches through `&mut` (it owns
    /// scratch DFA caches). The pre-split code cloned both compiled regexes
    /// on every hover to get around a borrow of the whole backend; a
    /// detector of its own needs no such workaround.
    pub(super) fn hover_at<T>(&mut self, terminal: &Term<T>, point: Point) -> Option<LinkHover> {
        if let Some((range, uri)) = declared_link_at(terminal, point) {
            return link_to(range, uri);
        }
        if let Some(range) = regex_match_at(terminal, point, &mut self.url_regex) {
            let mut url = match_text(terminal, &range);
            let extra = trailing_punctuation(&url);
            url.truncate(url.len() - extra);
            let end = range.end().sub(terminal, Boundary::None, extra);
            return (point <= end).then(|| link_to(*range.start()..=end, url)).flatten();
        }
        // pTerminal delta (Ctrl+click file paths): no URL under the
        // pointer — try a file-path candidate. It only becomes a
        // hover target (underline + clickable) if the file EXISTS,
        // which is what keeps the loose regex honest.
        let cwd = self.spawn_cwd.as_deref();
        [&mut self.quoted_regex, &mut self.path_regex].into_iter().find_map(|regex| {
            let range = regex_match_at(terminal, point, regex)?;
            let text = match_text(terminal, &range);
            let path = resolve_existing_file(&text, cwd).or_else(|| {
                // `(src/app.rs:12)`, `"C:\Program Files\x.txt"`
                let inner = text.trim_matches(['"', '\'', '`']).trim_start_matches(['(', '[']);
                resolve_existing_file(inner, cwd)
            })?;
            Some(LinkHover::File { range, path })
        })
    }

    /// pTerminal delta (Ctrl+click file paths): opened by pTerminal
    /// itself, not the OS — `TabTerm::ui` drains this into an editor
    /// tab in the active workspace.
    pub(super) fn request_file_open(&mut self, path: PathBuf) {
        self.file_open_request = Some(path);
    }

    /// pTerminal delta (Ctrl+click file paths): the pending "open this file
    /// in an editor tab" request from a Ctrl+click, if any. Drained once
    /// per frame by `TabTerm::ui`.
    pub(super) fn take_file_open_request(&mut self) -> Option<PathBuf> {
        self.file_open_request.take()
    }
}

/// Hands a URL to the OS.
pub(super) fn open_url(url: &str) {
    // pTerminal delta: 6 — upstream did
    // `open::that(url).unwrap_or_else(|_| panic!("link opening is failed"))`.
    // This runs on the UI thread, so a Ctrl+click on any link the OS
    // has no handler for (`mailto:` with no mail client, an unknown
    // scheme, a false-positive URL match in terminal output) took the
    // whole app down with it. A link that won't open is not worth a
    // crash: ignore the failure and leave the terminal alone.
    let _ = open::that(url);
}

/// Where a link leads, or `None` for one that must not be followed. A program
/// chooses an OSC 8 target freely and shows any text for it, so nothing here
/// may reach the OS as something to run: a `file:` link opens in the editor.
fn link_to(range: Match, uri: String) -> Option<LinkHover> {
    let (scheme, rest) = uri.split_once(':')?;
    match scheme.to_ascii_lowercase().as_str() {
        "file" => {
            let path = file_uri_path(rest)?;
            Some(LinkHover::File { range, path: resolve_existing_file(&path, None)? })
        },
        "http" | "https" | "mailto" | "ftp" | "git" | "ssh" | "news" | "magnet" | "ipfs" | "ipns"
        | "gemini" | "gopher" => Some(LinkHover::Url { range, url: uri }),
        _ => None,
    }
}

/// The local path in the part of a `file:` URI after the scheme.
fn file_uri_path(rest: &str) -> Option<String> {
    let after_host = rest.strip_prefix("//").map_or(Some(rest), |r| Some(&r[r.find('/')?..]))?;
    let mut bytes = Vec::new();
    let mut chars = after_host.bytes();
    while let Some(b) = chars.next() {
        if b == b'%' {
            let hex = [chars.next()?, chars.next()?];
            bytes.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            bytes.push(b);
        }
    }
    let path = String::from_utf8(bytes).ok()?;
    // `/C:/x` names a drive, not a root directory.
    match path.strip_prefix('/') {
        Some(drive) if drive.as_bytes().get(1) == Some(&b':') => Some(drive.to_owned()),
        _ => Some(path),
    }
}

/// The OSC 8 link of the cell at `point` and the cells around it that share it.
fn declared_link_at<T>(terminal: &Term<T>, point: Point) -> Option<(Match, String)> {
    let grid = terminal.grid();
    let link = grid[point].hyperlink()?;
    let same = |p: Point| grid[p].hyperlink().as_ref() == Some(&link);
    let (mut start, mut end) = (point, point);
    loop {
        let previous = start.sub(terminal, Boundary::Grid, 1);
        if previous == start || !same(previous) {
            break;
        }
        start = previous;
    }
    loop {
        let next = end.add(terminal, Boundary::Grid, 1);
        if next == end || !same(next) {
            break;
        }
        end = next;
    }
    Some((start..=end, link.uri().to_owned()))
}

/// How many bytes at the end of `url` belong to the sentence around it: final
/// punctuation, and a closing bracket the URL itself never opened.
fn trailing_punctuation(url: &str) -> usize {
    let mut rest = url;
    while let Some(last) = rest.chars().next_back() {
        let extra = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' => true,
            ')' => rest.matches(')').count() > rest.matches('(').count(),
            ']' => rest.matches(']').count() > rest.matches('[').count(),
            _ => false,
        };
        if !extra {
            break;
        }
        rest = &rest[..rest.len() - 1];
    }
    url.len() - rest.len()
}

/// The grid text covered by `range` — shared by the URL and file-path
/// hover extraction.
fn match_text<T>(terminal: &Term<T>, range: &Match) -> String {
    let start = *range.start();
    let end = *range.end();
    let mut text = String::from(terminal.grid().index(start).c);
    if start == end {
        return text;
    }
    for indexed in terminal.grid().iter_from(start) {
        if !indexed.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            text.push(indexed.c);
            text.extend(indexed.zerowidth().unwrap_or_default());
        }
        if indexed.point == end {
            break;
        }
    }
    text
}

/// Based on alacritty/src/display/hint.rs > regex_match_at
/// Retrieve the match, if the specified point is inside the content matching the regex.
fn regex_match_at<T>(
    terminal: &Term<T>,
    point: Point,
    regex: &mut RegexSearch,
) -> Option<Match> {
    let x = visible_regex_match_iter(terminal, regex).find(|rm| rm.contains(&point));
    x
}

/// Copied from alacritty/src/display/hint.rs:
/// Iterate over all visible regex matches.
fn visible_regex_match_iter<'a, T>(
    term: &'a Term<T>,
    regex: &'a mut RegexSearch,
) -> impl Iterator<Item = Match> + 'a {
    let viewport_start = Line(-(term.grid().display_offset() as i32));
    let viewport_end = viewport_start + term.bottommost_line();
    let mut start = term.line_search_left(Point::new(viewport_start, Column(0)));
    let mut end = term.line_search_right(Point::new(viewport_end, Column(0)));
    start.line = start.line.max(viewport_start - 100);
    end.line = end.line.min(viewport_end + 100);

    RegexIter::new(start, end, Direction::Right, term, regex)
        .skip_while(move |rm| rm.end().line < viewport_start)
        .take_while(move |rm| rm.start().line <= viewport_end)
}

/// pTerminal delta (Ctrl+click file paths): turns a regex match's text into
/// an absolute path of an EXISTING file, or `None`. Strips a trailing
/// `:line` or `:line:column` suffix (compiler/`file:line` convention — the editor has no
/// goto-line yet, so the number is dropped; ponytail ceiling). Relative
/// candidates resolve against `cwd` (the terminal's spawn directory).
fn resolve_existing_file(text: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    // Merely looking at `\\host\share` signs in to that host.
    if text.starts_with(['\\', '/']) && text[1..].starts_with(['\\', '/']) {
        return None;
    }
    let candidate = PathBuf::from(strip_line_suffix(strip_line_suffix(text)));
    let full = if candidate.is_absolute() {
        candidate
    } else {
        cwd?.join(candidate)
    };
    full.is_file().then_some(full)
}

/// `"src\app.rs:123"` → `"src\app.rs"`; leaves drive colons (`D:\x.rs`)
/// and non-numeric suffixes alone.
fn strip_line_suffix(s: &str) -> &str {
    match s.rsplit_once(':') {
        Some((head, tail))
            if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) =>
        {
            head
        }
        _ => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The target of the link at column `col` of a screen showing `output`,
    /// and the columns it underlines.
    fn link(output: &str, col: usize, cwd: Option<&Path>) -> Option<(String, usize, usize)> {
        use alacritty_terminal::event::VoidListener;
        use alacritty_terminal::term::{test::TermSize, Config};
        use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
        let mut term = Term::new(Config::default(), &TermSize::new(200, 5), VoidListener);
        Processor::<StdSyncHandler>::new().advance(&mut term, output.as_bytes());
        let mut links = LinkDetector::new(cwd.map(Path::to_owned));
        let (range, target) = match links.hover_at(&term, Point::new(Line(0), Column(col)))? {
            LinkHover::Url { range, url } => (range, url),
            LinkHover::File { range, path } => (range, path.display().to_string()),
        };
        Some((target, range.start().column.0, range.end().column.0))
    }

    #[test]
    fn a_url_ends_before_the_sentence_does() {
        let url = |s: &str| link(s, 8, None).map(|l| l.0);
        assert_eq!(link("see (https://a.co/b).", 8, None), Some(("https://a.co/b".into(), 5, 18)));
        assert_eq!(url("     https://a.co/x_(y)"), Some("https://a.co/x_(y)".into()));
        assert_eq!(url("     https://a.co/?q=1, then"), Some("https://a.co/?q=1".into()));
        assert_eq!(link("see (https://a.co/b).", 19, None), None);
    }

    #[test]
    fn a_link_the_program_declared_leads_to_its_target() {
        let osc8 = |uri: &str| format!("go \x1b]8;;{uri}\x1b\\here\x1b]8;;\x1b\\ now");
        assert_eq!(link(&osc8("https://a.co"), 4, None), Some(("https://a.co".into(), 3, 6)));
        assert_eq!(link(&osc8("https://a.co"), 8, None), None);
        assert_eq!(link(&osc8("ms-settings:display"), 4, None), None);
        assert_eq!(link(&osc8("file:///C:/no/such.exe"), 4, None), None);

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a b.txt");
        std::fs::write(&file, "x").unwrap();
        let slashed = file.display().to_string().replace('\\', "/").replace(' ', "%20");
        let uri = format!("file:///{}", slashed.trim_start_matches('/'));
        let target = link(&osc8(&uri), 4, None).expect("the file exists").0;
        assert_eq!(Path::new(&target), file);
    }

    #[test]
    fn paths_are_found_in_the_ways_tools_print_them() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["app/[id]/page.tsx", "src/a.rs", "my docs/b.txt"] {
            let f = dir.path().join(f);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "x").unwrap();
        }
        let found = |s: &str| {
            let (path, ..) = link(s, 9, Some(dir.path()))?;
            Some(path.replace('\\', "/").rsplit_once('/').unwrap().1.to_owned())
        };
        assert_eq!(found("at   src/a.rs:12:5").as_deref(), Some("a.rs"));
        assert_eq!(found("at  (src/a.rs:12)").as_deref(), Some("a.rs"));
        assert_eq!(found("at   app/[id]/page.tsx:3").as_deref(), Some("page.tsx"));
        assert_eq!(found("at  \"my docs/b.txt\"").as_deref(), Some("b.txt"));
        assert_eq!(found("at   src/missing.rs"), None);
    }

    #[test]
    fn a_malformed_file_link_is_ignored() {
        for rest in ["é:x", "/é:x", "//", "//host", "///C%3", "///%zz", "///%ff", ""] {
            if let Some(path) = file_uri_path(rest) {
                assert_eq!(resolve_existing_file(&path, None), None, "{rest}");
            }
        }
        assert_eq!(file_uri_path("///C:/a%20b").as_deref(), Some("C:/a b"));
        assert_eq!(file_uri_path("///%5C%5Chost/share/x").and_then(|p| resolve_existing_file(&p, None)), None);
    }

    #[test]
    fn network_paths_are_never_probed() {
        assert_eq!(resolve_existing_file(r"\\localhost\c$\Windows\win.ini", None), None);
        assert_eq!(resolve_existing_file("//localhost/c$/Windows/win.ini", None), None);
    }

    #[test]
    fn strip_line_suffix_rules() {
        assert_eq!(strip_line_suffix(r"src\app.rs:123"), r"src\app.rs");
        assert_eq!(strip_line_suffix("src/app.rs"), "src/app.rs");
        assert_eq!(strip_line_suffix(r"D:\x\y.rs"), r"D:\x\y.rs"); // drive colon
        assert_eq!(strip_line_suffix("a.rs:"), "a.rs:"); // empty suffix
        assert_eq!(strip_line_suffix("a.rs:12b"), "a.rs:12b"); // non-numeric
    }

    #[test]
    fn resolve_existing_file_checks_disk_and_resolves_relative() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("real.rs");
        std::fs::write(&f, "x").unwrap();

        // absolute, exists
        assert_eq!(
            resolve_existing_file(&f.display().to_string(), None),
            Some(f.clone())
        );
        // absolute with :line
        assert_eq!(
            resolve_existing_file(&format!("{}:42", f.display()), None),
            Some(f.clone())
        );
        // relative against cwd
        assert_eq!(
            resolve_existing_file("real.rs", Some(dir.path())),
            Some(f.clone())
        );
        // relative without a cwd -> None
        assert_eq!(resolve_existing_file("real.rs", None), None);
        // nonexistent -> None
        assert_eq!(
            resolve_existing_file("not-there.rs", Some(dir.path())),
            None
        );
        // a DIRECTORY is not an openable file
        assert_eq!(
            resolve_existing_file(&dir.path().display().to_string(), None),
            None
        );
    }
}
