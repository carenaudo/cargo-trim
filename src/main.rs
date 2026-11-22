mod cleanup;
mod discovery;

use clap::{error::ErrorKind, CommandFactory, Parser, ValueEnum};
use cleanup::{Analysis, Options, Retention, Status};
use discovery::{display_path, Evidence, Issue, Target};
use rayon::prelude::*;
use serde::Serialize;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

const MIB: u64 = 1024 * 1024;
const SECONDS_PER_DAY: u64 = 86400;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Format {
    Text,
    Json,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum IoMode {
    Parallel,
    Hdd,
}

#[derive(Parser, Debug)]
#[command(
    name = "cargo-trim",
    author = clap::crate_authors!(", "),
    version,
    about = "Recursively find and clean Cargo target build directories."
)]
struct Args {
    /// Root directory to scan [default: .]
    path: Option<PathBuf>,

    /// Preview the cleanup without deleting files
    #[arg(short = 'n', long)]
    dry_run: bool,

    /// Delete without prompting for confirmation
    #[arg(short = 'y', long)]
    yes: bool,

    /// Include targets modified at least this many days ago
    #[arg(short = 'd', long = "older", value_name = "DAYS", value_parser = clap::value_parser!(u64).range(..=u64::MAX / SECONDS_PER_DAY))]
    older_days: Option<u64>,

    /// Keep final outputs and installer bundles
    #[arg(short = 'k', long, value_enum, num_args = 0..=1, require_equals = true, default_missing_value = "newest")]
    keep_bin: Option<Retention>,

    /// Include targets whose observed logical size is at least this many MiB
    #[arg(long, default_value = "0", value_parser = clap::value_parser!(u64).range(..=u64::MAX / MIB))]
    min_mb: u64,

    /// Select a Cargo output directory directly (repeatable)
    #[arg(long, value_name = "PATH", conflicts_with = "path")]
    target_dir: Vec<PathBuf>,

    /// Allow an explicitly selected legacy target beside Cargo.toml
    #[arg(long, requires = "target_dir")]
    allow_unverified: bool,

    /// Exclude a directory and its descendants (repeatable, relative to the working directory)
    #[arg(long, value_name = "PATH")]
    exclude: Vec<PathBuf>,

    /// Use hdd to scan, measure, and clean in separate phases
    #[arg(
        long = "io",
        value_enum,
        default_value = "parallel",
        value_name = "MODE"
    )]
    io_mode: IoMode,

    /// Output format (json requires --dry-run or --yes)
    #[arg(long, value_enum, default_value = "text")]
    format: Format,
}

#[derive(Serialize)]
struct JsonReport<'a> {
    schema_version: u16,
    dry_run: bool,
    observed_bytes: u128,
    estimated_removable_bytes: u128,
    removed_bytes: u128,
    targets: Vec<JsonTarget<'a>>,
    errors: &'a [Issue],
}

#[derive(Serialize)]
struct JsonTarget<'a> {
    path: String,
    evidence: &'static str,
    eligible: bool,
    status: Status,
    observed_bytes: u128,
    estimated_removable_bytes: u128,
    removed_bytes: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    retained_paths: Option<Vec<String>>,
    errors: &'a [Issue],
}

fn explicit_targets(
    args: &Args,
    exclusions: &HashSet<PathBuf>,
    issues: &mut Vec<Issue>,
) -> Vec<Target> {
    let mut paths = HashSet::new();
    for path in &args.target_dir {
        match discovery::canonical_directory(path) {
            Ok(canonical) => {
                paths.insert(canonical);
            }
            Err(error) => issues.push(Issue::new(path, error)),
        }
    }
    let mut ordered: Vec<_> = paths.iter().collect();
    ordered.sort();
    ordered
        .into_iter()
        .filter_map(|path| {
            if path
                .ancestors()
                .skip(1)
                .any(|ancestor| paths.contains(ancestor))
            {
                issues.push(Issue::new(
                    path,
                    "explicit target directories must not overlap",
                ));
                return None;
            }
            if path.parent().is_none() || path.ancestors().any(|parent| exclusions.contains(parent))
            {
                issues.push(Issue::new(
                    path,
                    "explicit target is a filesystem root or is excluded",
                ));
                return None;
            }
            match discovery::explicit(path.clone(), args.allow_unverified) {
                Ok(target) => Some(target),
                Err(error) => {
                    issues.push(Issue::new(path, error));
                    None
                }
            }
        })
        .collect()
}

fn analyze_targets(
    args: &Args,
    exclusions: &HashSet<PathBuf>,
    issues: &mut Vec<Issue>,
) -> Vec<Analysis> {
    let executable = match std::env::current_exe().and_then(std::fs::canonicalize) {
        Ok(executable) => executable,
        Err(error) => {
            issues.push(Issue::new(
                std::path::Path::new("<running executable>"),
                error,
            ));
            return Vec::new();
        }
    };
    let options = Options {
        retention: args.keep_bin,
        dry_run: args.dry_run,
        min_bytes: args.min_mb * MIB,
        min_age: args
            .older_days
            .map(|days| Duration::from_secs(days * SECONDS_PER_DAY)),
        now: SystemTime::now(),
    };
    let analyze = |target| cleanup::analyze(target, &executable, exclusions, options);
    if !args.target_dir.is_empty() {
        let explicit = explicit_targets(args, exclusions, issues);
        return match args.io_mode {
            IoMode::Parallel => explicit.into_par_iter().filter_map(analyze).collect(),
            IoMode::Hdd => explicit.into_iter().filter_map(analyze).collect(),
        };
    }
    let path = args
        .path
        .as_deref()
        .unwrap_or_else(|| std::path::Path::new("."));
    let root = match discovery::canonical_directory(path) {
        Ok(root) => root,
        Err(error) => {
            issues.push(Issue::new(path, error));
            return Vec::new();
        }
    };
    let (mut targets, legacy): (Vec<_>, _) = match args.io_mode {
        IoMode::Hdd => {
            let mut discovered = Vec::new();
            let legacy =
                discover_recursive(root, exclusions, issues, |target| discovered.push(target));
            (discovered.into_iter().filter_map(analyze).collect(), legacy)
        }
        IoMode::Parallel => {
            // The caller walks the tree while the workers measure verified targets.
            let (completed, results) = mpsc::channel();
            let legacy = rayon::in_place_scope(|scope| {
                discover_recursive(root, exclusions, issues, |target| {
                    let completed = &completed;
                    scope.spawn(move |_| {
                        if let Some(analysis) = analyze(target) {
                            completed
                                .send(analysis)
                                .expect("results receiver outlives preflight");
                        }
                    });
                })
            });
            drop(completed);
            (results.into_iter().collect(), legacy)
        }
    };
    if let Some((legacy_targets, legacy_exclusions)) = legacy {
        // A nested target owns its measurements even when a filter hides its row.
        let analyze_legacy =
            |target| cleanup::analyze(target, &executable, &legacy_exclusions, options);
        match args.io_mode {
            IoMode::Parallel => {
                targets.par_extend(legacy_targets.into_par_iter().filter_map(analyze_legacy))
            }
            IoMode::Hdd => targets.extend(legacy_targets.into_iter().filter_map(analyze_legacy)),
        }
    }
    targets
}

fn discover_recursive(
    root: PathBuf,
    exclusions: &HashSet<PathBuf>,
    issues: &mut Vec<Issue>,
    mut on_verified: impl FnMut(Target),
) -> Option<(Vec<Target>, HashSet<PathBuf>)> {
    let mut legacy_targets = Vec::new();
    let mut legacy_exclusions = None;
    for result in discovery::scan(root, exclusions) {
        match result {
            Ok(target) if target.evidence == Evidence::Unverified => {
                legacy_exclusions
                    .get_or_insert_with(|| exclusions.clone())
                    .insert(target.path.clone());
                legacy_targets.push(target);
            }
            Ok(target) => {
                // Discovery visits parents first. Later targets may be nested
                // beneath a legacy target already seen.
                if let Some(legacy_exclusions) = &mut legacy_exclusions {
                    legacy_exclusions.insert(target.path.clone());
                }
                on_verified(target);
            }
            Err(error) => issues.push(error),
        }
    }
    legacy_exclusions.map(|exclusions| (legacy_targets, exclusions))
}

fn run(args: &Args) -> io::Result<bool> {
    let mut issues = Vec::new();
    let exclusions: HashSet<_> = args
        .exclude
        .iter()
        .filter_map(|path| match discovery::canonical_directory(path) {
            Ok(path) => Some(path),
            Err(error) => {
                issues.push(Issue::new(path, error));
                None
            }
        })
        .collect();
    let mut targets = analyze_targets(args, &exclusions, &mut issues);
    targets.sort_by(|a, b| {
        b.observed_bytes
            .cmp(&a.observed_bytes)
            .then_with(|| a.target.path.cmp(&b.target.path))
    });
    let planned = targets
        .iter()
        .filter(|target| target.status == Status::Planned)
        .count();
    let blocked = !issues.is_empty() || targets.iter().any(|target| !target.issues.is_empty());
    let mut stdout = io::stdout().lock();

    if matches!(args.format, Format::Text) {
        write_preview(&mut stdout, &targets, args.keep_bin.is_some())?;
        stdout.flush()?;
    }

    let status = if blocked {
        Status::Blocked
    } else if args.dry_run {
        Status::Preview
    } else if planned == 0 || args.yes || confirm(&mut stdout, planned, args.keep_bin.is_some())? {
        match args.io_mode {
            IoMode::Parallel => targets.par_iter_mut().for_each(Analysis::apply),
            IoMode::Hdd => targets.iter_mut().for_each(Analysis::apply),
        }
        Status::Cleaned
    } else {
        Status::Cancelled
    };
    for target in targets
        .iter_mut()
        .filter(|target| target.status == Status::Planned)
    {
        target.status = status;
    }

    match args.format {
        Format::Text => match status {
            Status::Blocked => writeln!(stdout, "Preflight failed. No files were deleted.")?,
            Status::Preview => writeln!(stdout, "Dry run. No files were deleted.")?,
            Status::Cancelled => writeln!(stdout, "Operation cancelled.")?,
            Status::Cleaned if planned > 0 => {
                for target in targets
                    .iter()
                    .filter(|target| matches!(target.status, Status::Cleaned | Status::Failed))
                {
                    writeln!(
                        stdout,
                        "{} {} (removed {})",
                        if target.status == Status::Cleaned {
                            "Cleaned"
                        } else {
                            "Partially cleaned or skipped"
                        },
                        display_path(&target.target.path),
                        format_bytes(target.removed_bytes)
                    )?;
                }
                let removed = targets.iter().map(|target| target.removed_bytes).sum();
                writeln!(stdout, "Removed {} (logical size).", format_bytes(removed))?;
            }
            _ => {}
        },
        Format::Json => write_json(&mut stdout, args, &targets, &issues)?,
    }
    stdout.flush()?;
    let mut stderr = io::stderr().lock();
    for issue in issues
        .iter()
        .chain(targets.iter().flat_map(|target| &target.issues))
    {
        writeln!(stderr, "{}: {}", issue.path, issue.message)?;
    }
    Ok(issues.is_empty() && targets.iter().all(|target| target.issues.is_empty()))
}

fn confirm(out: &mut impl Write, count: usize, keep_bin: bool) -> io::Result<bool> {
    let action = if keep_bin {
        "remove the artifacts scheduled for deletion"
    } else {
        "delete the selected target contents"
    };
    write!(out, "Clean {count} targets and {action}? (y/N): ")?;
    out.flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    Ok(input.trim().eq_ignore_ascii_case("yes") || input.trim().eq_ignore_ascii_case("y"))
}

fn write_json(
    out: &mut impl Write,
    args: &Args,
    targets: &[Analysis],
    errors: &[Issue],
) -> io::Result<()> {
    let report = JsonReport {
        schema_version: 1,
        dry_run: args.dry_run,
        observed_bytes: targets.iter().map(|target| target.observed_bytes).sum(),
        estimated_removable_bytes: targets.iter().map(|target| target.estimated_bytes).sum(),
        removed_bytes: targets.iter().map(|target| target.removed_bytes).sum(),
        targets: targets
            .iter()
            .map(|target| JsonTarget {
                path: display_path(&target.target.path),
                evidence: match target.target.evidence {
                    Evidence::Verified => "verified",
                    Evidence::Unverified => "unverified",
                    Evidence::Unrelated => "unrelated",
                },
                eligible: target.target.eligible() && target.status != Status::Protected,
                status: target.status,
                observed_bytes: target.observed_bytes,
                estimated_removable_bytes: target.estimated_bytes,
                removed_bytes: target.removed_bytes,
                retained_paths: args.keep_bin.map(|_| {
                    target
                        .retained
                        .iter()
                        .map(|path| display_path(&target.target.path.join(path)))
                        .collect()
                }),
                errors: &target.issues,
            })
            .collect(),
        errors,
    };
    serde_json::to_writer(&mut *out, &report)?;
    writeln!(out)
}

fn write_preview(out: &mut impl Write, targets: &[Analysis], keep_bin: bool) -> io::Result<()> {
    if targets.is_empty() {
        return writeln!(out, "No Cargo target directories matched.");
    }
    writeln!(
        out,
        "{:<68}  {:>12}  {:>12}  Status",
        "Target directory", "Logical size", "Removable"
    )?;
    for target in targets {
        let path = display_path(&target.target.path);
        let path = truncate_path(&path);
        let status = match target.status {
            Status::Unverified => "unverified",
            Status::Protected => "running executable",
            Status::Failed => "scan failed",
            _ if target.target.opted_in => "unverified (opted in)",
            _ => "eligible",
        };
        write!(
            out,
            "{path:<68}  {:>12}  {:>12}  {status}",
            format_bytes(target.observed_bytes),
            format_bytes(target.estimated_bytes)
        )?;
        if let Some(modified) = target.last_modified {
            let age = SystemTime::now().duration_since(modified);
            match age {
                Ok(age) => write!(
                    out,
                    "  ({} days since modification)",
                    age.as_secs() / SECONDS_PER_DAY
                )?,
                Err(_) => write!(out, "  (future modification time)")?,
            }
        }
        writeln!(out)?;
        if matches!(
            target.status,
            Status::Unverified | Status::Protected | Status::Failed
        ) {
            writeln!(out, "  {}", display_path(&target.target.path))?;
        }
        if keep_bin && !target.retained.is_empty() {
            writeln!(out, "  Keep in {}:", display_path(&target.target.path))?;
            for path in &target.retained {
                writeln!(out, "    {}", display_path(&target.target.path.join(path)))?;
            }
        }
    }
    let total = targets.iter().map(|target| target.estimated_bytes).sum();
    writeln!(
        out,
        "Estimated removable logical size: {}",
        format_bytes(total)
    )
}

fn truncate_path(path: &str) -> String {
    if path.chars().count() > 68 {
        let boundary = path
            .char_indices()
            .rev()
            .nth(64)
            .map_or(0, |(index, _)| index);
        format!("...{}", &path[boundary..])
    } else {
        path.to_owned()
    }
}

fn format_bytes(bytes: u128) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = "KiB";
    for next in ["MiB", "GiB", "TiB", "PiB", "EiB"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    format!("{value:.2} {unit}")
}

fn main() -> ExitCode {
    let mut raw_args = std::env::args_os();
    let binary = raw_args.next();
    let mut arguments = raw_args.peekable();
    // Cargo passes its external subcommand name before the user's arguments.
    if arguments
        .peek()
        .is_some_and(|arg| arg == OsStr::new("trim"))
    {
        arguments.next();
    }
    let args = Args::parse_from(binary.into_iter().chain(arguments));
    if matches!(args.format, Format::Json) && !args.dry_run && !args.yes {
        Args::command()
            .error(
                ErrorKind::MissingRequiredArgument,
                "--format json requires --dry-run or --yes",
            )
            .exit();
    }
    match run(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_metadata_comes_from_the_manifest() {
        let command = Args::command();
        assert_eq!(command.get_author(), Some("carenaudo, Antigravity"));
        assert_eq!(command.get_version(), Some(env!("CARGO_PKG_VERSION")));
    }
}
