# cargo-trim

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Rust](https://img.shields.io/badge/rust-1.85%2B-orange.svg)](https://www.rust-lang.org)
[![OS: Windows | Linux | macOS](https://img.shields.io/badge/OS-Windows%20%7C%20Linux%20%7C%20macOS-blue.svg)](https://github.com/carenaudoplq/cargo-trim)

A fast, lightweight, and cross-platform CLI tool & Cargo plugin to recursively find, analyze, and clean Cargo `target/` build directories across deeply nested project hierarchies. Runs seamlessly on **Windows, Linux, and macOS**.

```powershell
cargo trim D:\programacion --dry-run
cargo trim D:\programacion --older 14 --keep-bin --dry-run
cargo trim --target-dir D:\rust-cache --dry-run --format json
```

---

## ⚖️ Comparison: `cargo-trim` vs. `kondo` vs. `cargo-sweep`


### Key Differences in Short:
* **vs. `kondo`:**
  * **No missed nested targets:** `kondo` stops recursing once it matches a parent project (e.g. if a folder has Python `.venv` or Node `package.json`, it misses all nested Rust `target/` folders). `cargo-trim` finds all nested targets regardless of parent structure.
  * **Granular cache cleaning:** `kondo` only performs a complete directory wipe. `cargo-trim` supports smart cache pruning (`-k`) to keep your compiled binaries ready to execute.
* **vs. `cargo-sweep`:**
  * **Fast parallel filesystem scanning:** `cargo-sweep` relies on Cargo metadata queries which can be slow or fail across large multi-language drives. `cargo-trim` scans the filesystem directly with multi-threaded parallel walkers.
  * **Clear instant overview:** `cargo-trim` displays a neat, sorted summary table with project paths, human-readable sizes (GB/MB), and last-active dates before you decide to clean.

---

## ⚡ Why `cargo-trim`?

Rust's `target/` directories accumulate gigabytes of build artifacts, intermediate object files, incremental caches, and test binaries.

Existing tools often struggle with real-world developer workspaces:
* **Nested Projects & Monorepos:** General-purpose cleaners often stop descending into subfolders once they encounter a parent project marker (e.g. Python `.venv` or Node `package.json`), completely missing multi-gigabyte Rust targets nested deeper in the tree.
* **Granular Control:** Sometimes you want to clean **only stale projects** untouched for weeks, or clean **only intermediate cache files** while preserving your compiled executables.

`cargo-trim` solves this with deep parallel directory traversal and smart filtering.

---

## ✨ Features

* **Deep Recursive Traversal:** Scans arbitrary directory depths without stopping at parent boundaries.
* **Parallel Performance:** Parallel analysis and cleanup across independent targets powered by [Rayon](https://crates.io/crates/rayon).
* **Dual Execution Mode:** Runs directly as `cargo trim` or as a standalone binary `cargo-trim.exe`.
* **Safe Dry-Run Mode (`-n`):** Inspect targets and potential space savings before making any changes.
* **Age-Based Filtering (`-d` / `--older`):** Include targets whose newest observed file or target-root modification is at least N days old.
* **Keep Latest Binaries (`-k` / `--keep-bin`):** Keeps the newest copy of each executable and shared library by filename and modification time within each target architecture, plus installer bundles. Trims other artifacts throughout `debug/`, `release/`, custom profiles, and nested directories.
* **Self-Protection:** Automatically detects and avoids deleting the directory containing the currently running `cargo-trim` binary.

---

## 📦 Installation

### From Source (Local Repository)
```bash
git clone https://github.com/carenaudoplq/cargo-trim.git
cd cargo-trim
cargo install --path .
```

### Standalone Executable
Build an optimized, standalone binary:
```bash
cargo build --release
# The single binary is located at ./target/release/cargo-trim.exe
```

---

## 🚀 Usage

### 1. Preview / Dry Run
Analyze disk usage across the current folder or a specific directory:
```bash
# Current directory
cargo trim -n

# Specific path
cargo trim /path/to/projects -n
```

### 2. Interactive Cleanup
Scans all targets and prompts with `(y/N)` before deleting:
```bash
cargo trim
```

### 3. Automated / Non-Interactive Clean
Clean all found target directories immediately:
```bash
cargo trim -y
```

### 4. Clean Stale Projects Only
Clean targets whose last observed modification was at least 14 days ago:
```bash
cargo trim -d 14
```

### 5. Smart Cache Clean (Keep Final Executables)
Reclaim disk space while keeping the newest copy of each compiled program or shared library:
```bash
cargo trim -k
```

Preview the exact retained paths and estimated reclaimable file size first:

```powershell
cargo trim D:\programacion -k -n
```

Use `--keep-bin=all-profiles` to keep final outputs from every profile. With bare `--keep-bin` or `-k`, the newest file by modification time wins for each filename across profiles within the same target architecture (host and explicit target directories are kept separate); ties use path order. Outputs stay in their original locations. Windows `.exe`, `.dll`, Unix extensionless executable files, `.so` (including versioned names), `.dylib`, and `.wasm` outputs are recognized. Executables and libraries inside Cargo cache directories (`deps`, `incremental`, `build`, `.fingerprint`, `examples`) or tool caches (`rust-analyzer`, `flycheck*`, `llvm-cov-target`, `nextest`, `criterion`, `tmp`, `doc`, `package`) are not final-output candidates. Sibling shared libraries are also retained alongside selected outputs to avoid mixing runtime dependencies from different builds.

Installer files (`.msi`, `.msix`, `.msixbundle`, `.appx`, `.appxbundle`, `.dmg`, `.pkg`, `.deb`, `.rpm`, `.AppImage`, `.apk`, `.aab`) and entire `bundle/`, `packager/`, `.app`, `.framework`, and `.bundle` directories, plus top-level `wix/` and `distrib/` directories, are retained, including their resources. Bundles are kept intact rather than deduplicated. Installer and bundle exceptions do not apply inside cache directories. Profiles do not require cache markers, so repeated cleanup and separate Cargo build directories are supported. Other artifacts—including `.pdb`, `.rlib`, `.rmeta`, captures, and old executable copies—are deleted from both debug and release builds. Cargo identification markers are retained. Arbitrary runtime assets outside bundles are not inferred; inspect the preview if your program needs them. Symbolic links outside retained bundles cause planning to stop without deleting files.

Size totals count logical file bytes. Actual space reclaimed can differ because of hard links, compression, and sparse files. Deletion totals include successful removals from partially cleaned targets. During a recursive scan, cargo-trim starts analyzing each target as soon as it is verified and waits for all preflight checks before deleting. If discovery or planning fails, it shows the available preview and stops before deletion. During cleanup it reports failures and continues independent planned removals. Stop builds before trimming. Cargo-trim rechecks targets and planned entries for changes it can observe before removing them.

### 6. Filter by Minimum Size
List or clean targets whose observed logical size meets a minimum in MiB:
```bash
cargo trim --min-mb 100 -n
```

---

## Target verification and exclusions

Automatic cleanup requires a Cargo cache tag with the expected signature and Cargo comment, or a regular `.rustc_info.json` containing Cargo cache data. A directory named `target` beside `Cargo.toml` is shown as unverified when neither marker is valid. To clean a legacy target, name it explicitly and opt in after inspecting its contents.

In recursive scans, discovered targets nested inside an unverified target are measured separately. Each file contributes to one target’s size and age filters.

```powershell
cargo trim --target-dir .\legacy-project\target --allow-unverified --dry-run
```

Use `--target-dir` for custom Cargo output directories. Repeat it to select multiple directories, or pass a positional root to scan recursively. Repeat `--exclude` to leave directories and their descendants untouched, including folders within a selected target. Relative paths resolve from the working directory. Excluded files do not count toward size or age filters.

Full cleanup preserves Cargo markers when an exclusion keeps the target directory or when artifact removal fails. This lets a later run find the target again. When the entire directory is scheduled for removal, cargo-trim removes its markers after the other entries.

```powershell
cargo trim D:\projects --exclude D:\projects\archive --exclude D:\projects\game\target\assets --dry-run
```

## Scanning a spinning hard drive

`--io hdd` finishes discovery before measuring targets, then measures and cleans one target at a time. This reduces competing disk access when several targets share one mechanical drive. Performance depends on the drive and the directory layout.

```powershell
cargo trim D:\projects --io hdd --dry-run
```

## CLI options

| Option | Effect |
|---|---|
| `[PATH]` | Scan recursively from this root. Defaults to the current directory. |
| `-n`, `--dry-run` | Preview without deleting. Takes precedence over `--yes`. |
| `-y`, `--yes` | Run without the confirmation prompt. |
| `-d DAYS`, `--older DAYS` | Include targets last modified at least this many days ago. |
| `-k`, `--keep-bin[=MODE]` | Keep final outputs and installer bundles. Modes are `newest` (default) and `all-profiles`. |
| `--min-mb N` | Include targets at or above this many MiB of observed logical file size. |
| `--target-dir PATH` | Select a Cargo output directory explicitly. Repeatable and mutually exclusive with `[PATH]`. |
| `--allow-unverified` | Allow cleanup of an explicit legacy `target` beside `Cargo.toml`. Requires `--target-dir`. |
| `--exclude PATH` | Preserve a directory and its descendants. Repeatable. |
| `--io MODE` | Use `parallel` (default) or `hdd` for one filesystem phase and target at a time. |
| `--format text\|json` | Choose the report format. JSON requires `--dry-run` or `--yes`. |
| `-h`, `--help` | Show all CLI options. |
| `-V`, `--version` | Show the cargo-trim version. |

## Automation and exit codes

`--format json` writes one report to stdout. Schema version `1` includes full target paths, eligibility, status, observed and estimated removable logical bytes, bytes actually removed, and errors. In keep-bin mode it also lists retained paths. Diagnostics go to stderr. Paths that cannot be represented as UTF-8 appear with replacement characters in the report.

- `0` for a successful preview or cleanup, no matches, or a declined prompt.
- `1` for a filesystem failure, failed preflight, or incomplete cleanup.
- `2` for invalid CLI arguments.

---

## 📄 License

This project is licensed under the [MIT License](LICENSE).
