use std::collections::BTreeSet;
use std::fmt;
use std::ops::Bound;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};

/// A path below the project root, with `/` between its parts. It cannot lead out of the project or into a `.git` folder,
/// and no listing can have what [`RelPath::beside`] names.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct RelPath(String);

impl RelPath {
    pub fn parse(text: &str) -> Result<Self> {
        let drive = matches!(text.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic());
        // Git's exclude file has no way to write a line break; Windows forbids `:` (NTFS alternate data streams).
        let no_colon = !cfg!(windows) || !text.contains(':');
        let written = !text.contains('\\') && !text.contains(char::is_control) && no_colon;
        let allowed = !drive && written && text.split('/').all(is_ordinary);
        ensure!(allowed, "{text:?} is not a path inside the project");
        Ok(Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The folders on the way to this path, from the outermost.
    pub fn folders(&self) -> impl Iterator<Item = Self> + '_ {
        self.above().map(|folder| Self(folder.to_owned()))
    }

    /// The names of [`RelPath::folders`], for looking them up.
    pub fn above(&self) -> impl DoubleEndedIterator<Item = &str> {
        self.0.match_indices('/').filter_map(|(end, _)| self.0.get(..end))
    }

    /// Those of `files` that cannot be beside this one, since a file and a folder cannot have one name.
    pub fn misfits<'a>(&self, files: &'a BTreeSet<Self>) -> impl Iterator<Item = &'a Self> {
        let folder = format!("{}/", self.0);
        let inside = files.range::<str, _>((Bound::Included(folder.as_str()), Bound::Unbounded));
        let inside: Vec<_> = inside.take_while(|path| path.0.starts_with(&folder)).collect();
        self.above().filter_map(|above| files.get(above)).collect::<Vec<_>>().into_iter().chain(inside)
    }

    /// Whether the path or a folder above it is among those that `named` knows.
    pub fn is_within(&self, named: impl Fn(&str) -> bool) -> bool {
        named(&self.0) || self.above().any(named)
    }

    pub fn folded(&self) -> Self {
        Self(self.0.to_ascii_lowercase())
    }

    /// Where the file of this path is while another takes its place.
    pub fn beside(&self) -> Self {
        let (folder, name) = self.0.split_at(self.0.rfind('/').map_or(0, |end| end + 1));
        Self(format!("{folder}.{name}{BESIDE}"))
    }

    pub fn is_below(&self, folder: &Self) -> bool {
        self.0.strip_prefix(&folder.0).is_some_and(|rest| rest.starts_with('/'))
    }

    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }

    pub fn join_to(&self, root: &Path) -> PathBuf {
        if cfg!(windows) {
            self.0.split('/').fold(root.to_owned(), |path, part| path.join(part))
        } else {
            root.join(&self.0)
        }
    }

    /// Whether a symlink placed at `self` pointing to `target` stays inside the project and never enters `.git`.
    pub fn resolves_inside(&self, target: &Path) -> bool {
        self.resolved(target).is_some()
    }

    pub fn resolved(&self, target: &Path) -> Option<Self> {
        let mut stack: Vec<String> = self.0.split('/').map(str::to_owned).collect();
        stack.pop();
        for part in target.components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => {
                    stack.pop()?;
                }
                Component::Normal(name) => {
                    let name = name.to_str()?;
                    if !is_ordinary(name) {
                        return None;
                    }
                    stack.push(name.to_owned());
                }
                Component::RootDir | Component::Prefix(_) => return None,
            }
        }
        (!stack.is_empty()).then(|| Self(stack.join("/")))
    }

    /// The argument that limits a git command to this path, counted from the root of the working folder.
    pub fn pathspec(&self) -> String {
        format!(":(top,literal){self}")
    }

    /// The line of a git exclude or attributes file that means exactly this path.
    pub fn git_line(&self) -> String {
        let line = Pattern::naming(self);
        match line.strip_suffix(' ') {
            Some(start) => format!("/{start}\\ "),
            None => format!("/{line}"),
        }
    }
}

impl std::borrow::Borrow<str> for RelPath {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RelPath {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Self> {
        Self::parse(&text)
    }
}

const BESIDE: &str = ".folay~";

/// Windows ignores dots and spaces at the end of a name, knows `.git` as `git~1`, and treats `name:stream` as `name`.
fn is_ordinary(part: &str) -> bool {
    let base = part.split(':').next().unwrap_or(part);
    let name = base.trim_end_matches(['.', ' ']);
    !part.trim_end_matches(['.', ' ']).is_empty()
        && !name.is_empty()
        && !name.eq_ignore_ascii_case(".git")
        && !name.eq_ignore_ascii_case("git~1")
        && !name.ends_with(BESIDE)
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The key of a path rule: one path, a folder with everything in it (`name/`), or a glob.
#[derive(Debug)]
pub enum Pattern {
    Path(RelPath),
    Folder(RelPath),
    Glob { text: String, matcher: GlobMatcher },
}

impl Pattern {
    pub fn parse(text: &str) -> Result<Self> {
        match (literal(text), text.strip_suffix('/')) {
            (Some(path), None) => Ok(Self::Path(RelPath::parse(&path)?)),
            (Some(path), Some(_)) => Ok(Self::Folder(RelPath::parse(path.trim_end_matches('/'))?)),
            (None, None) => glob(text),
            (None, Some(_)) => glob(&format!("{text}**")),
        }
    }

    /// The text of the pattern that means exactly this path.
    pub fn naming(path: &RelPath) -> String {
        let mut text = String::new();
        for c in path.0.chars() {
            if SPECIAL.contains(&c) {
                text.push('\\');
            }
            text.push(c);
        }
        text
    }

    pub fn matches(&self, path: &RelPath) -> bool {
        match self {
            Self::Path(own) => own == path,
            Self::Folder(own) => path.is_below(own),
            Self::Glob { matcher, .. } => matcher.is_match(&path.0),
        }
    }

    pub fn names(&self, path: &RelPath) -> bool {
        matches!(self, Self::Path(own) if own == path)
    }

    /// The line of a git exclude file with the same meaning.
    pub fn git_line(&self) -> String {
        match self {
            Self::Path(path) => path.git_line(),
            Self::Folder(path) => format!("/{}/", Self::naming(path)),
            Self::Glob { text, .. } => format!("/{text}"),
        }
    }

    /// The argument that limits a git command to these paths, counted from the root of the working folder.
    pub fn pathspec(&self) -> String {
        match self {
            Self::Path(path) => path.pathspec(),
            Self::Folder(path) => format!(":(top,literal){path}/"),
            Self::Glob { text, .. } => format!(":(top,glob){text}"),
        }
    }
}

const SPECIAL: [char; 4] = ['*', '?', '[', '\\'];

/// The text without its escapes, or `None` if it has a special character that is not escaped.
fn literal(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let mut plain = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\\' => plain.push(chars.next()?),
            c if SPECIAL.contains(&c) => return None,
            c => plain.push(c),
        }
    }
    Some(plain)
}

/// Braces are ordinary characters, as they are for git. Control characters cannot appear in exclude files.
fn glob(text: &str) -> Result<Pattern> {
    ensure!(!text.contains(char::is_control), "{text:?} is not a valid pattern");
    let plain = text.replace('{', "[{]").replace('}', "[}]");
    let glob = GlobBuilder::new(&plain).literal_separator(true).backslash_escape(true).build();
    let matcher = glob.with_context(|| format!("{text:?} is not a valid pattern"))?.compile_matcher();
    Ok(Pattern::Glob { text: text.to_owned(), matcher })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_cannot_leave_the_project_or_enter_git() {
        for bad in [
            "",
            "/a",
            "../a",
            "a/../b",
            "./a",
            "a//b",
            "a/",
            ".git/hooks/x",
            "sub/.GIT/config",
            ".git./x",
            "git~1/x",
            "C:/a",
            "a\\b",
            "a\nb",
            RelPath::parse("a/b").unwrap().beside().as_str(),
        ] {
            assert!(RelPath::parse(bad).is_err(), "{bad}");
        }
        for good in ["a", "a/b c", ".gitignore", ".github/x", "é"] {
            assert!(RelPath::parse(good).is_ok(), "{good}");
        }
        assert_eq!(RelPath::parse("at 10:30").is_err(), cfg!(windows));
    }

    #[test]
    fn patterns_match_a_path_a_folder_or_a_glob() {
        let matches =
            |pattern: &str, path: &str| Pattern::parse(pattern).unwrap().matches(&RelPath::parse(path).unwrap());
        assert!(matches("NOTES.md", "NOTES.md") && !matches("NOTES.md", "x/NOTES.md"));
        assert!(matches(".notes/", ".notes/a/b") && !matches(".notes/", ".notes2/a"));
        assert!(matches("*.meta", "a.meta") && !matches("*.meta", "data/a.meta"));
        assert!(matches("**/*.meta", "data/a.meta"));
        assert!(matches("*/notes/", "a/notes/b/c") && !matches("*/notes/", "notes/b"));
    }

    #[test]
    fn a_path_with_special_characters_can_be_named() {
        let path = RelPath::parse("a[1]*").unwrap();
        let pattern = Pattern::parse(&Pattern::naming(&path)).unwrap();
        assert!(pattern.names(&path) && !Pattern::parse("a[1]*").unwrap().names(&path));
    }
}
