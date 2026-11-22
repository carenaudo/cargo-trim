use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, Metadata, OpenOptions};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

pub const MARKERS: [&str; 2] = ["CACHEDIR.TAG", ".rustc_info.json"];

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

pub fn is_reparse_point(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Evidence {
    Verified,
    Unverified,
    Unrelated,
}

#[derive(serde::Serialize, Debug)]
pub struct Issue {
    pub path: String,
    pub message: String,
}

impl Issue {
    pub fn new(path: &Path, error: impl std::fmt::Display) -> Self {
        Self {
            path: display_path(path),
            message: error.to_string(),
        }
    }
}

pub struct Target {
    pub path: PathBuf,
    pub evidence: Evidence,
    pub opted_in: bool,
}

impl Target {
    pub fn eligible(&self) -> bool {
        self.evidence == Evidence::Verified || self.opted_in
    }
}

pub fn display_path(path: &Path) -> String {
    let display = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(unc) = display.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{unc}");
        }
        if matches!(path.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), std::path::Prefix::VerbatimDisk(_)))
        {
            return display[4..].to_owned();
        }
    }
    display.into_owned()
}

pub fn canonical_directory(path: &Path) -> io::Result<PathBuf> {
    let canonical = fs::canonicalize(path)?;
    if !fs::metadata(&canonical)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "expected a directory",
        ));
    }
    Ok(canonical)
}

/// Walk the canonical path one component at a time, without following aliases
/// introduced since the scan. The returned directory anchors later operations.
pub fn open_directory(path: &Path) -> io::Result<Dir> {
    let mut components = path.components().peekable();
    let mut root = PathBuf::new();
    while matches!(
        components.peek(),
        Some(Component::Prefix(_) | Component::RootDir)
    ) {
        root.push(components.next().unwrap().as_os_str());
    }
    let mut dir = Dir::open_ambient_dir(root, ambient_authority())?;
    for component in components {
        dir = open_child_directory(&dir, component.as_os_str())?;
    }
    Ok(dir)
}

pub fn open_child_directory(parent: &Dir, name: &std::ffi::OsStr) -> io::Result<Dir> {
    let dir = parent.open_dir_nofollow(name)?;
    #[cfg(windows)]
    if is_reparse_point(&dir.dir_metadata()?) {
        return Err(io::Error::other("directory is a reparse point"));
    }
    Ok(dir)
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_marker(dir: &Dir, name: &str) -> io::Result<Option<cap_std::fs::File>> {
    let Some(metadata) = optional(dir.symlink_metadata(name))? else {
        return Ok(None);
    };
    if !metadata.is_file() || is_reparse_point(&metadata) {
        return Ok(None);
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_fs_ext::OpenOptionsSyncExt;
        options.nonblock(true);
    }
    let file = dir.open_with(name, &options)?;
    let metadata = file.metadata()?;
    Ok((metadata.is_file() && !is_reparse_point(&metadata)).then_some(file))
}

pub fn verified_marker(dir: &Dir) -> io::Result<Option<&'static str>> {
    if let Some(tag) = read_marker(dir, MARKERS[0])? {
        let mut lines = BufReader::new(tag.take(4096)).split(b'\n');
        let signature = lines.next().transpose()?;
        let author = lines.next().transpose()?;
        if signature
            .as_deref()
            .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
            == Some(b"Signature: 8a477f597d28d172789f06886806bc55")
            && author
                .as_deref()
                .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
                == Some(b"# This file is a cache directory tag created by cargo.")
        {
            return Ok(Some(MARKERS[0]));
        }
    }
    if let Some(cache) = read_marker(dir, MARKERS[1])? {
        return match serde_json::from_reader::<_, Value>(BufReader::new(cache)) {
            Ok(cache) => Ok((cache.get("rustc_fingerprint").is_some_and(Value::is_u64)
                && cache.get("outputs").is_some_and(Value::is_object)
                && cache.get("successes").is_some_and(Value::is_object))
            .then_some(MARKERS[1])),
            Err(error) if error.is_io() => Err(io::Error::other(error)),
            Err(_) => Ok(None),
        };
    }
    Ok(None)
}

pub fn is_legacy(path: &Path, parent: &Dir) -> io::Result<bool> {
    if path.file_name().is_none_or(|name| name != "target") {
        return Ok(false);
    }
    Ok(optional(parent.symlink_metadata("Cargo.toml"))?
        .is_some_and(|meta| meta.is_file() && !is_reparse_point(&meta)))
}

fn evidence(path: &Path) -> io::Result<Evidence> {
    // Discovery provides canonical parents and skips links. Apply reopens every
    // component without following links before checking these markers again.
    let dir = Dir::open_ambient_dir(path, ambient_authority())?;
    if verified_marker(&dir)?.is_some() {
        return Ok(Evidence::Verified);
    }
    if path.file_name().is_some_and(|name| name == "target") {
        let parent = Dir::open_ambient_dir(path.parent().unwrap(), ambient_authority())?;
        if is_legacy(path, &parent)? {
            return Ok(Evidence::Unverified);
        }
    }
    Ok(Evidence::Unrelated)
}

pub fn scan(
    root: PathBuf,
    exclusions: &HashSet<PathBuf>,
) -> impl Iterator<Item = Result<Target, Issue>> + '_ {
    let excluded = root.ancestors().any(|path| exclusions.contains(path));
    let mut walker = WalkDir::new(&root).follow_root_links(false).into_iter();
    std::iter::from_fn(move || {
        if excluded {
            return None;
        }
        while let Some(entry) = walker.next() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => return Some(Err(Issue::new(error.path().unwrap_or(&root), &error))),
            };
            if !entry.file_type().is_dir() {
                continue;
            }
            let path = entry.path();
            if exclusions.contains(path)
                || matches!(
                    entry.file_name().to_str(),
                    Some(".git" | ".venv" | "node_modules")
                )
            {
                walker.skip_current_dir();
                continue;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                match entry.metadata() {
                    Ok(meta) if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 => {}
                    Ok(_) => {
                        walker.skip_current_dir();
                        continue;
                    }
                    Err(error) => {
                        walker.skip_current_dir();
                        return Some(Err(Issue::new(path, error)));
                    }
                }
            }
            if entry.file_name() != "target" {
                continue;
            }
            match evidence(path) {
                Ok(Evidence::Unrelated) => {}
                Ok(evidence) => {
                    if evidence == Evidence::Verified {
                        walker.skip_current_dir();
                    }
                    return Some(Ok(Target {
                        path: path.to_owned(),
                        evidence,
                        opted_in: false,
                    }));
                }
                Err(error) => return Some(Err(Issue::new(path, error))),
            }
        }
        None
    })
}

pub fn explicit(path: PathBuf, allow_unverified: bool) -> io::Result<Target> {
    let evidence = evidence(&path)?;
    if evidence == Evidence::Unrelated {
        return Err(io::Error::other("no valid Cargo target markers found"));
    }
    Ok(Target {
        path,
        evidence,
        opted_in: allow_unverified && evidence == Evidence::Unverified,
    })
}
