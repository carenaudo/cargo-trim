use crate::discovery::{self, Evidence, Issue, Target, MARKERS};
use cap_fs_ext::DirExt;
use cap_std::fs::{Dir, Metadata};
use clap::ValueEnum;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use walkdir::WalkDir;

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Retention {
    Newest,
    AllProfiles,
}

#[derive(Clone, Copy)]
pub struct Options {
    pub retention: Option<Retention>,
    pub dry_run: bool,
    pub min_bytes: u64,
    pub min_age: Option<Duration>,
    pub now: SystemTime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Snapshot {
    kind: Kind,
    len: u64,
    modified: SystemTime,
    identity: (u64, u64),
    attributes: u32,
}

impl Snapshot {
    fn read(meta: &Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        let (identity, attributes) = {
            use cap_std::fs::MetadataExt;
            ((meta.dev(), meta.ino()), meta.mode())
        };
        #[cfg(windows)]
        let (identity, attributes) = {
            use cap_std::fs::MetadataExt;
            ((meta.creation_time(), 0), meta.file_attributes())
        };
        let kind = if meta.is_symlink() {
            Kind::Symlink
        } else if discovery::is_reparse_point(meta) {
            Kind::Other
        } else if meta.is_dir() {
            Kind::Directory
        } else if meta.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        Ok(Self {
            kind,
            len: meta.len(),
            modified: meta.modified()?.into_std(),
            identity,
            attributes,
        })
    }

    fn matches(&self, current: &Self) -> bool {
        self == current
            || (self.kind == Kind::Directory
                && current.kind == Kind::Directory
                && self.identity == current.identity
                && self.attributes == current.attributes)
    }
}

struct PlannedFile {
    path: PathBuf,
    before: Snapshot,
    original_directory: usize,
    keep: bool,
    output: bool,
    shared_library: bool,
}

struct PlannedDirectory {
    path: PathBuf,
    before: Snapshot,
    parent: Option<usize>,
    protected: bool,
    files: Vec<usize>,
    children: Vec<usize>,
}

struct Inventory {
    directories: Vec<PlannedDirectory>,
    files: Vec<PlannedFile>,
    root_markers: Vec<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Planned,
    Unverified,
    Protected,
    Preview,
    Cancelled,
    Blocked,
    Cleaned,
    Failed,
}

pub struct Analysis {
    pub target: Target,
    pub observed_bytes: u128,
    pub last_modified: Option<SystemTime>,
    pub estimated_bytes: u128,
    pub removed_bytes: u128,
    pub retained: Vec<PathBuf>,
    pub status: Status,
    pub issues: Vec<Issue>,
    inventory: Option<Inventory>,
}

struct Frame {
    in_cache: bool,
    opaque: bool,
    directory: usize,
}

pub fn analyze(
    target: Target,
    executable: &Path,
    exclusions: &HashSet<PathBuf>,
    options: Options,
) -> Option<Analysis> {
    let protected = executable.starts_with(&target.path);
    let mut analysis = Analysis {
        observed_bytes: 0,
        last_modified: None,
        estimated_bytes: 0,
        removed_bytes: 0,
        retained: Vec::new(),
        status: if protected {
            Status::Protected
        } else if target.eligible() {
            Status::Planned
        } else {
            Status::Unverified
        },
        issues: Vec::new(),
        inventory: None,
        target,
    };
    let plan = analysis.status == Status::Planned;
    let retention = options.retention.filter(|_| plan);
    let inventory_needed = plan && (retention.is_some() || !options.dry_run);
    let mut inventory = Inventory {
        directories: Vec::new(),
        files: Vec::new(),
        root_markers: Vec::new(),
    };
    let mut kept_exclusion = false;
    let mut marker_bytes = 0;
    let mut frames: Vec<Frame> = Vec::new();
    let root = &analysis.target.path;
    let mut walker = WalkDir::new(root).follow_root_links(false).into_iter();
    while let Some(entry) = walker.next() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                analysis
                    .issues
                    .push(Issue::new(error.path().unwrap_or(root), &error));
                continue;
            }
        };
        let path = entry.path();
        let depth = entry.depth();
        frames.truncate(depth);
        let parent = frames.last();
        let in_cache = parent.is_some_and(|frame| frame.in_cache);
        let opaque = parent.is_some_and(|frame| frame.opaque);
        if depth != 0 && exclusions.contains(path) {
            kept_exclusion = true;
            if let Some(directory) =
                parent.and_then(|frame| inventory.directories.get_mut(frame.directory))
            {
                directory.protected = true;
            }
            walker.skip_current_dir();
            continue;
        }
        let metadata = entry
            .metadata()
            .map(Metadata::from_just_metadata)
            .map_err(io::Error::other);
        let (meta, before) =
            match metadata.and_then(|meta| Snapshot::read(&meta).map(|before| (meta, before))) {
                Ok(pair) => pair,
                Err(error) => {
                    analysis.issues.push(Issue::new(path, error));
                    if entry.file_type().is_dir() {
                        walker.skip_current_dir();
                    }
                    continue;
                }
            };
        if depth == 0 || before.kind == Kind::File {
            analysis.last_modified = Some(
                analysis
                    .last_modified
                    .map_or(before.modified, |time| time.max(before.modified)),
            );
        }
        if before.kind == Kind::File {
            analysis.observed_bytes += u128::from(before.len);
        }
        let relative = || {
            path.strip_prefix(root)
                .expect("walker yielded a path below its root")
        };
        if before.kind == Kind::Directory {
            let bundle = retention.is_some()
                && !opaque
                && !in_cache
                && depth != 0
                && is_bundle(
                    &entry.file_name().to_string_lossy().to_ascii_lowercase(),
                    depth,
                );
            if bundle {
                analysis.retained.push(relative().to_owned());
                inventory.directories[parent.unwrap().directory].protected = true;
            }
            let directory = inventory.directories.len();
            if inventory_needed && !opaque && !bundle {
                let parent_index = parent.map(|frame| frame.directory);
                inventory.directories.push(PlannedDirectory {
                    path: relative().to_owned(),
                    before,
                    parent: parent_index,
                    protected: depth == 0 && retention.is_some(),
                    files: Vec::new(),
                    children: Vec::new(),
                });
                if let Some(index) = parent_index {
                    inventory.directories[index].children.push(directory);
                }
            }
            frames.push(Frame {
                in_cache: in_cache || (retention.is_some() && is_cache(entry.file_name())),
                opaque: opaque || bundle,
                directory,
            });
            continue;
        }
        if entry.file_type().is_dir() {
            walker.skip_current_dir();
        }
        if opaque || !plan {
            continue;
        }
        if depth == 0
            || before.kind == Kind::Other
            || (retention.is_some() && before.kind == Kind::Symlink)
        {
            analysis.issues.push(Issue::new(
                path,
                "unsupported entry type for this cleanup mode",
            ));
            continue;
        }
        let marker = depth == 1
            && MARKERS
                .iter()
                .any(|name| marker_matches(entry.file_name(), name));
        if marker && before.kind == Kind::File {
            marker_bytes += u128::from(before.len);
        }
        if !inventory_needed {
            continue;
        }
        let path = relative();
        let shared_library = retention.is_some() && !in_cache && is_shared_library(path);
        let output = retention.is_some()
            && !in_cache
            && (shared_library
                || is_executable(path, &meta)
                || path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("wasm")));
        let keep = retention.is_some() && (marker || (!in_cache && is_installer(path)));
        // A smart preview only needs paths that could survive retention.
        if options.dry_run && !keep && !output {
            analysis.estimated_bytes += u128::from(before.len);
            continue;
        }
        let directory = parent.unwrap().directory;
        if marker && retention.is_none() {
            inventory.root_markers.push(inventory.files.len());
        } else {
            inventory.directories[directory]
                .files
                .push(inventory.files.len());
        }
        inventory.files.push(PlannedFile {
            path: path.to_owned(),
            before,
            original_directory: directory,
            keep,
            output,
            shared_library,
        });
    }
    if analysis.issues.is_empty()
        && (analysis.observed_bytes < u128::from(options.min_bytes)
            || options.min_age.is_some_and(|minimum| {
                analysis
                    .last_modified
                    .and_then(|time| options.now.duration_since(time).ok())
                    .is_none_or(|age| age < minimum)
            }))
    {
        return None;
    }
    if analysis.issues.is_empty() && plan {
        if let Some(retention) = retention {
            retain_outputs(&mut inventory, retention);
            analysis.retained.extend(
                inventory
                    .files
                    .iter()
                    .filter(|file| file.keep)
                    .map(|file| file.path.clone()),
            );
            analysis.retained.sort();
            analysis.estimated_bytes += inventory
                .files
                .iter()
                .filter(|file| !file.keep)
                .map(|file| u128::from(file.before.len))
                .sum::<u128>();
        } else {
            analysis.estimated_bytes =
                analysis.observed_bytes - if kept_exclusion { marker_bytes } else { 0 };
        }
        if !options.dry_run {
            for file in inventory.files.iter().filter(|file| file.keep) {
                inventory.directories[file.original_directory].protected = true;
            }
            for index in (1..inventory.directories.len()).rev() {
                if inventory.directories[index].protected {
                    let parent = inventory.directories[index].parent.unwrap();
                    inventory.directories[parent].protected = true;
                }
            }
            analysis.inventory = Some(inventory);
        }
    } else if !analysis.issues.is_empty() {
        analysis.estimated_bytes = 0;
        analysis.status = Status::Failed;
    }
    Some(analysis)
}

fn retain_outputs(inventory: &mut Inventory, retention: Retention) {
    let mut newest = HashMap::<(&Path, &OsStr), usize>::new();
    let mut output_dirs = HashSet::new();
    if matches!(retention, Retention::AllProfiles) {
        for file in &mut inventory.files {
            file.keep |= file.output;
        }
        return;
    }
    for (index, file) in inventory
        .files
        .iter()
        .enumerate()
        .filter(|(_, file)| file.output)
    {
        let scope = file
            .path
            .parent()
            .and_then(Path::parent)
            .unwrap_or(Path::new(""));
        let key = (scope, file.path.file_name().unwrap());
        let winner = newest.entry(key).or_insert(index);
        let old = &inventory.files[*winner];
        if (file.before.modified, &file.path) > (old.before.modified, &old.path) {
            *winner = index;
        }
    }
    let winners: Vec<_> = newest.into_values().collect();
    for winner in winners {
        let file = &mut inventory.files[winner];
        file.keep = true;
        output_dirs.insert(file.original_directory);
    }
    for file in &mut inventory.files {
        file.keep |= file.shared_library && output_dirs.contains(&file.original_directory);
    }
}

fn check(before: &Snapshot, metadata: Metadata) -> io::Result<()> {
    if before.matches(&Snapshot::read(&metadata)?) {
        Ok(())
    } else {
        Err(io::Error::other("entry changed since planning"))
    }
}

impl Analysis {
    pub fn apply(&mut self) {
        let Some(inventory) = self.inventory.take() else {
            return;
        };
        let root = &self.target.path;
        let result = (|| {
            let parent = discovery::open_directory(
                root.parent()
                    .ok_or_else(|| io::Error::other("filesystem root is not a cleanup target"))?,
            )?;
            let name = root.file_name().unwrap();
            let dir = parent.open_dir_nofollow(name)?;
            check(&inventory.directories[0].before, dir.dir_metadata()?)?;
            let verified_marker = discovery::verified_marker(&dir)?;
            if verified_marker.is_none()
                && (self.target.evidence == Evidence::Verified
                    || !self.target.opted_in
                    || !discovery::is_legacy(root, &parent)?)
            {
                return Err(io::Error::other(
                    "target no longer has the required Cargo evidence",
                ));
            }
            for file in inventory
                .files
                .iter()
                .filter(|file| file.keep && file.output)
            {
                let recheck = (|| {
                    let mut output_dir = dir.try_clone()?;
                    for component in file.path.parent().unwrap().components() {
                        output_dir =
                            discovery::open_child_directory(&output_dir, component.as_os_str())?;
                    }
                    check(
                        &file.before,
                        output_dir.symlink_metadata(file.path.file_name().unwrap())?,
                    )
                })();
                if let Err(error) = recheck {
                    self.issues.push(Issue::new(&root.join(&file.path), error));
                }
            }
            if !self.issues.is_empty() {
                return Ok(());
            }
            apply_tree(
                dir,
                &inventory,
                root,
                &mut self.issues,
                &mut self.removed_bytes,
                verified_marker,
            );
            if !inventory.directories[0].protected && self.issues.is_empty() {
                remove_empty_directory(&parent, name, &inventory.directories[0].before)?;
            }
            Ok::<_, io::Error>(())
        })();
        if let Err(error) = result {
            self.issues.push(Issue::new(root, error));
        }
        self.status = if self.issues.is_empty() {
            Status::Cleaned
        } else {
            Status::Failed
        };
    }
}

fn remove_empty_directory(parent: &Dir, name: &OsStr, before: &Snapshot) -> io::Result<()> {
    check(before, parent.symlink_metadata(name)?)?;
    parent.remove_dir(name)
}

struct ApplyFrame {
    dir: Dir,
    index: usize,
    next_child: usize,
    prior_issues: usize,
}

fn apply_tree(
    dir: Dir,
    inventory: &Inventory,
    root: &Path,
    issues: &mut Vec<Issue>,
    removed: &mut u128,
    verified_marker: Option<&str>,
) {
    let mut frames = Vec::new();
    let mut next = Some((dir, 0));
    loop {
        if let Some((dir, index)) = next.take() {
            let prior_issues = issues.len();
            apply_files(&dir, index, inventory, root, issues, removed);
            frames.push(ApplyFrame {
                dir,
                index,
                next_child: 0,
                prior_issues,
            });
        }
        let Some(frame) = frames.last_mut() else {
            break;
        };
        let directory = &inventory.directories[frame.index];
        if let Some(&index) = directory.children.get(frame.next_child) {
            frame.next_child += 1;
            let child = &inventory.directories[index];
            let opened = frame
                .dir
                .open_dir_nofollow(child.path.file_name().unwrap())
                .and_then(|dir| {
                    check(&child.before, dir.dir_metadata()?)?;
                    Ok(dir)
                });
            match opened {
                Ok(dir) => next = Some((dir, index)),
                Err(error) => issues.push(Issue::new(&root.join(&child.path), error)),
            }
            continue;
        }
        let frame = frames.pop().unwrap();
        if frame.index == 0 && !directory.protected && issues.is_empty() {
            if let Err(issue) =
                remove_root_markers(&frame.dir, inventory, root, removed, verified_marker)
            {
                issues.push(issue);
            }
        }
        if let Some(parent) = frames
            .last()
            .filter(|_| !directory.protected && frame.prior_issues == issues.len())
        {
            drop(frame.dir);
            let name = directory.path.file_name().unwrap();
            if let Err(error) = remove_empty_directory(&parent.dir, name, &directory.before) {
                issues.push(Issue::new(&root.join(&directory.path), error));
            }
        }
    }
}

fn marker_matches(name: &OsStr, marker: &str) -> bool {
    if cfg!(windows) {
        name.eq_ignore_ascii_case(marker)
    } else {
        name == marker
    }
}

fn remove_root_markers(
    dir: &Dir,
    inventory: &Inventory,
    root: &Path,
    removed: &mut u128,
    verified_marker: Option<&str>,
) -> Result<(), Issue> {
    let markers = &inventory.root_markers;
    if markers.is_empty() {
        return Ok(());
    }
    // If another process added files during cleanup, leave the evidence for a retry.
    let entries = dir.entries().map_err(|error| Issue::new(root, error))?;
    for entry in entries {
        let name = entry.map_err(|error| Issue::new(root, error))?.file_name();
        if !markers
            .iter()
            .any(|&i| inventory.files[i].path.as_os_str() == name)
        {
            return Err(Issue::new(
                &root.join(name),
                "unexpected entry remains after cleanup",
            ));
        }
    }
    // Keep the marker that verified the target until every other removal succeeds.
    let last = verified_marker.and_then(|marker| {
        markers
            .iter()
            .filter(|&&i| marker_matches(inventory.files[i].path.as_os_str(), marker))
            .max_by_key(|&&i| inventory.files[i].path.as_os_str() == marker)
    });
    for &index in markers
        .iter()
        .filter(|index| Some(*index) != last)
        .chain(last)
    {
        let file = &inventory.files[index];
        *removed += remove_planned_file(dir, file)
            .map_err(|error| Issue::new(&root.join(&file.path), error))?;
    }
    Ok(())
}

fn remove_planned_file(dir: &Dir, file: &PlannedFile) -> io::Result<u128> {
    let name = file.path.file_name().unwrap();
    check(&file.before, dir.symlink_metadata(name)?)?;
    dir.remove_file_or_symlink(name)?;
    Ok(if file.before.kind == Kind::File {
        u128::from(file.before.len)
    } else {
        0
    })
}

fn apply_files(
    dir: &Dir,
    index: usize,
    inventory: &Inventory,
    root: &Path,
    issues: &mut Vec<Issue>,
    removed: &mut u128,
) {
    let directory = &inventory.directories[index];
    for &index in &directory.files {
        let file = &inventory.files[index];
        if file.keep {
            continue;
        }
        match remove_planned_file(dir, file) {
            Ok(bytes) => *removed += bytes,
            Err(error) => issues.push(Issue::new(&root.join(&file.path), error)),
        }
    }
}

fn is_shared_library(path: &Path) -> bool {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    name.ends_with(".dll")
        || name.ends_with(".dylib")
        || name.ends_with(".so")
        || name.contains(".so.")
}

fn is_executable(path: &Path, meta: &Metadata) -> bool {
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return true;
    }
    #[cfg(unix)]
    {
        use cap_std::fs::PermissionsExt;
        return path.extension().is_none() && meta.permissions().mode() & 0o111 != 0;
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

fn is_installer(path: &Path) -> bool {
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    matches!(
        ext.as_str(),
        "msi"
            | "msix"
            | "msixbundle"
            | "appx"
            | "appxbundle"
            | "dmg"
            | "pkg"
            | "deb"
            | "rpm"
            | "appimage"
            | "apk"
            | "aab"
    )
}

fn is_cache(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    matches!(
        name.as_ref(),
        "deps"
            | "incremental"
            | "build"
            | ".fingerprint"
            | "examples"
            | "rust-analyzer"
            | "llvm-cov-target"
            | "nextest"
            | "criterion"
            | "tmp"
            | "doc"
            | "package"
    ) || name.starts_with("flycheck")
}

fn is_bundle(name: &str, depth: usize) -> bool {
    matches!(name, "bundle" | "packager")
        || (depth == 1 && matches!(name, "wix" | "distrib"))
        || [".app", ".framework", ".bundle"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "cargo-trim-apply-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            let fixture = Self(fs::canonicalize(root).unwrap());
            fs::create_dir(fixture.0.join("debug")).unwrap();
            fs::write(
                fixture.0.join(".rustc_info.json"),
                r#"{"rustc_fingerprint":42,"outputs":{},"successes":{}}"#,
            )
            .unwrap();
            fixture
        }

        fn plan(&self, retention: Option<Retention>) -> Analysis {
            let target = discovery::explicit(self.0.clone(), false).unwrap();
            let analysis = analyze(
                target,
                Path::new("unrelated-executable"),
                &HashSet::new(),
                Options {
                    dry_run: false,
                    retention,
                    min_bytes: 0,
                    min_age: None,
                    now: SystemTime::now(),
                },
            )
            .unwrap();
            assert!(analysis.issues.is_empty());
            analysis
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn a_changed_file_is_preserved_and_independent_entries_are_removed() {
        let fixture = Fixture::new();
        let first = fixture.0.join("debug/first.pdb");
        let last = fixture.0.join("debug/last.pdb");
        fs::write(&first, b"first").unwrap();
        fs::write(&last, b"last").unwrap();

        let mut plan = fixture.plan(Some(Retention::Newest));
        fs::write(&first, b"changed file contents").unwrap();
        plan.apply();
        assert_eq!(plan.status, Status::Failed);
        assert_eq!(plan.removed_bytes, 4, "{:?}", plan.issues);
        assert!(first.exists());
        assert!(!last.exists());
        assert!(plan
            .issues
            .iter()
            .any(|issue| issue.message.contains("changed")));
    }

    #[test]
    fn changed_retained_output_blocks_its_target_before_deleting() {
        let fixture = Fixture::new();
        let output = fixture.0.join("debug/app.exe");
        let artifact = fixture.0.join("debug/app.pdb");
        fs::write(&output, b"old").unwrap();
        fs::write(&artifact, b"artifact").unwrap();
        let mut plan = fixture.plan(Some(Retention::Newest));
        fs::write(&output, b"changed executable").unwrap();
        plan.apply();
        assert_eq!(plan.status, Status::Failed);
        assert_eq!(plan.removed_bytes, 0);
        assert!(artifact.exists());
    }

    #[test]
    fn target_evidence_is_validated_again_before_apply() {
        let fixture = Fixture::new();
        let artifact = fixture.0.join("debug/app.pdb");
        fs::write(&artifact, b"artifact").unwrap();
        let mut plan = fixture.plan(None);
        fs::write(fixture.0.join(".rustc_info.json"), "{}").unwrap();
        plan.apply();
        assert_eq!(plan.status, Status::Failed);
        assert_eq!(plan.removed_bytes, 0);
        assert!(artifact.exists());
    }

    #[test]
    fn a_new_root_entry_survives_full_cleanup_along_with_the_cargo_marker() {
        let fixture = Fixture::new();
        let artifact = fixture.0.join("debug/cache.pdb");
        fs::write(&artifact, b"cache").unwrap();
        let mut plan = fixture.plan(None);
        let new = fixture.0.join("new-file");
        fs::write(&new, b"new").unwrap();

        plan.apply();
        assert_eq!(plan.status, Status::Failed);
        assert_eq!(plan.removed_bytes, 5);
        assert!(!artifact.exists());
        assert!(new.exists());
        assert!(fixture.0.join(".rustc_info.json").is_file());
    }
}
