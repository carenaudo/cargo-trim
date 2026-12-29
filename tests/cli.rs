use serde_json::Value;
use std::ffi::OsStr;
use std::fs::{self, File, FileTimes};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

const CARGO_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";
const BINARY: &str = env!("CARGO_BIN_EXE_cargo-trim");

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "cargo-trim-cli-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("{error}"),
            }
        }
    }

    fn write(&self, relative: &str, contents: impl AsRef<[u8]>) -> PathBuf {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    fn target(&self, relative: &str) -> PathBuf {
        self.write(&format!("{relative}/CACHEDIR.TAG"), CARGO_TAG)
            .parent()
            .unwrap()
            .to_owned()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(BINARY);
        command.current_dir(&self.0);
        command
    }

    fn run(&self, arguments: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Output {
        self.command().args(arguments).output().unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn report(output: Output, expected_code: i32) -> Value {
    assert_eq!(
        output.status.code(),
        Some(expected_code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema_version"], 1);
    value
}

fn set_modified(file: &Path, time: SystemTime) {
    File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_times(FileTimes::new().set_modified(time))
        .unwrap();
}

#[test]
fn only_valid_cargo_markers_or_a_manifest_find_candidates() {
    let fixture = Fixture::new();
    fixture.target("tagged/target");
    fixture.write(
        "info/target/.rustc_info.json",
        r#"{"rustc_fingerprint":42,"outputs":{},"successes":{}}"#,
    );
    fixture.write("invalid/target/.rustc_info.json", "{}");
    fixture.write(
        "other/target/CACHEDIR.TAG",
        CARGO_TAG.replace("created by cargo", "for cargo files"),
    );
    fixture.write("capital/Target/CACHEDIR.TAG", CARGO_TAG);
    fixture.write("legacy/Cargo.toml", "");
    let ordinary = fixture.write("legacy/target/manual.txt", "ordinary file");
    let result = report(fixture.run(["-n", "--format", "json"]), 0);
    let targets = result["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 3);
    assert_eq!(
        targets
            .iter()
            .filter(|target| target["eligible"] == true)
            .count(),
        2
    );
    let legacy = targets
        .iter()
        .find(|target| target["evidence"] == "unverified")
        .unwrap();
    assert_eq!(legacy["status"], "unverified");
    assert_eq!(legacy["estimated_removable_bytes"], 0);

    report(fixture.run(["legacy", "-y", "--format", "json"]), 0);
    assert!(ordinary.exists());
    report(
        fixture.run([
            "-y",
            "--target-dir",
            "legacy/target",
            "--allow-unverified",
            "--format",
            "json",
        ]),
        0,
    );
    assert!(!ordinary.exists());
}

#[test]
fn nested_targets_are_counted_once_under_legacy_targets() {
    let fixture = Fixture::new();
    fixture.write("outer/Cargo.toml", "");
    let outer = fixture.write("outer/target/manual.txt", "outer");
    fixture.write("outer/target/middle/Cargo.toml", "");
    let middle = fixture.write("outer/target/middle/target/manual.txt", "middle");
    let inner = "outer/target/middle/target/inner/target";
    let verified = fixture.target(inner);
    let artifact_size = 1024 * 1024;
    fixture.write(&format!("{inner}/artifact"), vec![0; artifact_size]);
    let inner_size = CARGO_TAG.len() + artifact_size;

    let preview = report(fixture.run(["-n", "--format", "json"]), 0);
    assert_eq!(preview["observed_bytes"], 5 + 6 + inner_size);
    assert_eq!(preview["estimated_removable_bytes"], inner_size);
    let targets = preview["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 3);
    assert_eq!(targets[0]["observed_bytes"], inner_size);
    assert_eq!(targets[1]["observed_bytes"], 6);
    assert_eq!(targets[2]["observed_bytes"], 5);
    assert_eq!(targets[1]["status"], "unverified");
    assert_eq!(targets[2]["status"], "unverified");
    let hdd = report(fixture.run(["-n", "--format", "json", "--io", "hdd"]), 0);
    assert_eq!(hdd, preview);

    let filtered = report(fixture.run(["-n", "--format", "json", "--min-mb", "1"]), 0);
    assert_eq!(filtered["targets"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["observed_bytes"], inner_size);

    let applied = report(fixture.run(["-y", "--format", "json"]), 0);
    assert_eq!(applied["removed_bytes"], inner_size);
    assert!(outer.exists() && middle.exists());
    assert!(!verified.exists());
}

#[test]
fn hdd_mode_preserves_preview_and_cleanup_behavior() {
    let fixture = Fixture::new();
    fixture.target("one/target");
    fixture.target("two/target");
    let output = fixture.write("one/target/release/app.exe", "keep");
    let cache_one = fixture.write("one/target/debug/deps/cache", "one");
    let cache_two = fixture.write("two/target/debug/deps/cache", "two");

    let parallel = report(
        fixture.run(["-kn", "--format", "json", "--io", "parallel"]),
        0,
    );
    let hdd = report(fixture.run(["-kn", "--format", "json", "--io", "hdd"]), 0);
    assert_eq!(hdd, parallel);
    assert_eq!(hdd["estimated_removable_bytes"], 6);

    let blocked = report(
        fixture.run([
            "-y",
            "-k",
            "--format",
            "json",
            "--io",
            "hdd",
            "--target-dir",
            "one/target",
            "--target-dir",
            "missing",
        ]),
        1,
    );
    assert_eq!(blocked["targets"][0]["status"], "blocked");
    assert!(cache_one.exists());

    let applied = report(fixture.run(["-ky", "--format", "json", "--io", "hdd"]), 0);
    assert_eq!(applied["removed_bytes"], 6);
    assert!(output.exists());
    assert!(!cache_one.exists() && !cache_two.exists());
}

#[test]
fn custom_targets_are_deduplicated_and_overlap_is_rejected() {
    let fixture = Fixture::new();
    let custom = fixture.target("my-cache");
    fixture.target("my-cache/nested");
    let scan = report(fixture.run(["-n", "--format", "json"]), 0);
    assert!(scan["targets"].as_array().unwrap().is_empty());
    let selected = report(
        fixture.run([
            "trim",
            "-n",
            "--format",
            "json",
            "--target-dir",
            "my-cache",
            "--target-dir",
            "./my-cache",
        ]),
        0,
    );
    assert_eq!(selected["targets"].as_array().unwrap().len(), 1);
    assert!(Path::new(selected["targets"][0]["path"].as_str().unwrap()).is_absolute());
    let overlap = report(
        fixture.run([
            "-y",
            "--format",
            "json",
            "--target-dir",
            "my-cache",
            "--target-dir",
            "my-cache/nested",
        ]),
        1,
    );
    assert!(overlap["errors"][0]["message"]
        .as_str()
        .unwrap()
        .contains("overlap"));
    assert!(custom.exists());
}

#[test]
fn exclusions_protect_both_projects_and_subtrees() {
    let fixture = Fixture::new();
    let ignored = fixture.target("ignored/project/target");
    let target = fixture.target("keep/target");
    let preserved = fixture.write("keep/target/debug/assets/large.bin", [0; 400]);
    let removed = fixture.write("keep/target/debug/cache.pdb", "delete");
    let excluded = [
        "--format",
        "json",
        "--exclude",
        "ignored",
        "--exclude",
        "keep/target/debug/assets",
    ];
    let preview = report(fixture.run(["-n"].into_iter().chain(excluded)), 0);
    assert_eq!(preview["estimated_removable_bytes"], 6);
    let report_value = report(fixture.run(["-y"].into_iter().chain(excluded)), 0);
    assert_eq!(report_value["targets"].as_array().unwrap().len(), 1);
    assert_eq!(report_value["observed_bytes"], CARGO_TAG.len() + 6);
    assert_eq!(report_value["removed_bytes"], 6);
    assert!(ignored.exists() && target.exists() && preserved.exists());
    assert!(!removed.exists());
    let new_cache = fixture.write("keep/target/debug/new.pdb", "new");
    let repeated = report(fixture.run(["-y"].into_iter().chain(excluded)), 0);
    assert_eq!(repeated["removed_bytes"], 3);
    assert!(!new_cache.exists() && preserved.exists());
    assert!(target.join("CACHEDIR.TAG").is_file());
    let result = report(
        fixture.run([
            "-n",
            "--format",
            "json",
            "ignored/project",
            "--exclude",
            "ignored",
        ]),
        0,
    );
    assert!(result["targets"].as_array().unwrap().is_empty());
    report(
        fixture.run([
            "-y",
            "--format",
            "json",
            "--target-dir",
            "ignored/project/target",
            "--exclude",
            "ignored",
        ]),
        1,
    );
}

#[test]
fn invalid_cli_and_filesystem_inputs_have_distinct_exit_codes() {
    let fixture = Fixture::new();
    fixture.write("file", "");
    for input in ["missing", "file"] {
        let output = report(fixture.run([input, "-n", "--format", "json"]), 1);
        assert_eq!(output["errors"][0]["path"], input);
    }
    for arguments in [
        vec!["--older", "18446744073709551615"],
        vec!["--min-mb", "18446744073709551615"],
        vec!["--format", "json"],
        vec!["--allow-unverified"],
        vec![".", "--target-dir", "any"],
    ] {
        assert_eq!(fixture.run(arguments).status.code(), Some(2));
    }
}

#[test]
fn unicode_paths_render_and_native_paths_reach_the_parser() {
    let fixture = Fixture::new();
    let directory = format!("é{}/target", "x".repeat(57));
    fixture.target(&directory);
    let output = fixture.run([&directory, "-n"]);
    assert!(output.status.success(), "{:?}", output);
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .contains("Dry run."));

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = OsStr::from_bytes(b"non-utf8-\xff");
        // macOS refuses to create names that are not UTF-8. The path must still
        // get past the parser (exit code 2) and be reported as unusable (1).
        let expected_code = if cfg!(target_os = "macos") {
            1
        } else {
            fs::create_dir(fixture.0.join(path)).unwrap();
            0
        };
        report(
            fixture.run([
                path,
                OsStr::new("-n"),
                OsStr::new("--format"),
                OsStr::new("json"),
            ]),
            expected_code,
        );
    }
}

#[test]
fn size_threshold_is_inclusive_and_future_timestamps_do_not_match_age() {
    let fixture = Fixture::new();
    fixture.target("target");
    let artifact = fixture.write("target/artifact", vec![0; 1024 * 1024 - CARGO_TAG.len()]);
    let result = report(fixture.run(["-n", "--format", "json", "--min-mb", "1"]), 0);
    assert_eq!(result["observed_bytes"], 1024 * 1024);
    set_modified(&artifact, SystemTime::now() + Duration::from_secs(3600));
    let result = report(fixture.run(["-n", "--format", "json", "--older", "0"]), 0);
    assert!(result["targets"].as_array().unwrap().is_empty());
}

#[test]
fn preflight_failure_blocks_all_targets_and_dry_run_wins_over_yes() {
    let fixture = Fixture::new();
    fixture.target("cache");
    let artifact = fixture.write("cache/safe.bin", "safe");
    let failed = report(
        fixture.run([
            "-y",
            "--format",
            "json",
            "--target-dir",
            "cache",
            "--target-dir",
            "missing",
        ]),
        1,
    );
    assert_eq!(failed["targets"][0]["status"], "blocked");
    assert!(artifact.exists());
    let preview = report(
        fixture.run(["-n", "-y", "--format", "json", "--target-dir", "cache"]),
        0,
    );
    assert_eq!(preview["targets"][0]["status"], "preview");
    assert_eq!(preview["removed_bytes"], 0);
    assert!(artifact.exists());
}

#[test]
fn keep_bin_modes_preserve_bundles_libraries_installers_and_target_architectures() {
    let fixture = Fixture::new();
    let preserved = [
        "target/debug/app.exe",
        "target/debug/runtime.dll",
        "target/release/libplugin.so.1",
        "target/custom/libcustom.dylib",
        "target/aarch64-pc-windows-msvc/release/app.exe",
        "target/x86_64-pc-windows-msvc/release/app.exe",
        "target/wasm32-unknown-unknown/release/app.wasm",
        "target/release/bundle/nsis/setup.exe",
        "target/release/packager/resources/config.json",
        "target/debug/Game.app/Contents/Resources/icon.png",
        "target/release/Plugin.framework/Resources/data.bin",
        "target/wix/source.wxs",
        "target/distrib/app.tar.gz",
        "target/packages/game.AppImage",
        "target/packages/game.msi",
    ];
    let removed = [
        "target/debug/app.pdb",
        "target/release/.cargo-lock",
        "target/release/app.d",
        "target/release/libapp.a",
        "target/nested/release/deps/app.rmeta",
        "target/debug/deps/app.exe",
        "target/custom/deps/plugin.dll",
        "target/release/examples/app.exe",
        "target/release/build/pkg/out/setup.msi",
        "target/release/build/pkg/out/bundle/data.bin",
        "target/rust-analyzer/debug/app.exe",
        "target/flycheck0/debug/app.exe",
        "target/llvm-cov-target/release/app.exe",
        "target/nextest/app.exe",
        "target/criterion/app.exe",
        "target/tmp/app.exe",
        "target/doc/demo.wasm",
        "target/package/demo/target/release/app.exe",
        "target/performance/frame.rgba",
    ];
    fixture.target("target");
    for path in preserved {
        let output = fixture.write(path, "keep");
        set_modified(&output, SystemTime::UNIX_EPOCH + Duration::from_secs(2000));
    }
    for path in removed {
        fixture.write(path, "trim");
    }
    let original_release = fixture.write("target/release/app.exe", "old");
    set_modified(
        &original_release,
        SystemTime::UNIX_EPOCH + Duration::from_secs(1000),
    );

    let newest = report(fixture.run(["-kn", "--format", "json"]), 0);
    let all = report(
        fixture.run(["--keep-bin=all-profiles", "-n", "--format", "json"]),
        0,
    );
    assert_eq!(newest["estimated_removable_bytes"], removed.len() * 4 + 3);
    assert_eq!(all["estimated_removable_bytes"], removed.len() * 4);
    assert!(all["targets"][0]["retained_paths"]
        .as_array()
        .unwrap()
        .iter()
        .any(|value| {
            Path::new(value.as_str().unwrap()).ends_with(Path::new("target/release/app.exe"))
        }));
    let applied = report(
        fixture.run(["--keep-bin=all-profiles", "-y", "--format", "json"]),
        0,
    );
    assert_eq!(applied["removed_bytes"], removed.len() * 4);
    assert!(original_release.exists());
    let applied = report(fixture.run(["-k", "-y", "--format", "json"]), 0);
    assert_eq!(applied["removed_bytes"], 3);
    assert!(!original_release.exists());
    assert!(!fixture.0.join("target/debug/deps").exists());
    for path in preserved {
        assert!(fixture.0.join(path).exists(), "{path}");
    }
    for path in removed {
        assert!(!fixture.0.join(path).exists(), "{path}");
    }
    let repeated = report(fixture.run(["--keep-bin", "-y", "--format", "json"]), 0);
    assert_eq!(repeated["removed_bytes"], 0);
}

/// Runs a freshly copied executable. A process forked by a parallel test can
/// briefly inherit the copy's write handle, and Unix refuses to run the file
/// until that handle closes, so retry that one error for a bounded time.
fn output_when_ready(command: &mut Command) -> Output {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match command.output() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            result => return result.unwrap(),
        }
    }
}

#[test]
fn cancel_prompt_preserves_the_target_and_self_protection_precedes_estimation() {
    let fixture = Fixture::new();
    let target = fixture.target("target");
    let artifact = fixture.write("target/file", "keep");
    let mut child = fixture
        .command()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"no\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .contains("cancelled"));
    let executable = target.join(Path::new(BINARY).file_name().unwrap());
    fs::copy(BINARY, &executable).unwrap();
    let result = report(
        output_when_ready(
            Command::new(executable)
                .current_dir(&fixture.0)
                .args(["-y", "--format", "json"]),
        ),
        0,
    );
    assert_eq!(result["targets"][0]["status"], "protected");
    assert_eq!(result["estimated_removable_bytes"], 0);
    assert!(artifact.exists());
}

#[cfg(windows)]
#[test]
fn recursive_discovery_errors_block_cleanup_of_other_targets() {
    use std::os::windows::fs::OpenOptionsExt;
    let fixture = Fixture::new();
    fixture.target("first/target");
    let artifact = fixture.write("first/target/artifact", "keep");
    let later = fixture.target("later/target");
    let _locked = File::options()
        .read(true)
        .share_mode(0)
        .open(later.join("CACHEDIR.TAG"))
        .unwrap();

    let result = report(fixture.run(["-y", "--format", "json"]), 1);
    assert_eq!(result["targets"].as_array().unwrap().len(), 1);
    assert_eq!(result["targets"][0]["status"], "blocked");
    assert_eq!(result["errors"].as_array().unwrap().len(), 1);
    assert!(Path::new(result["errors"][0]["path"].as_str().unwrap()).ends_with("later/target"));
    assert!(artifact.exists());
}

#[cfg(windows)]
#[test]
fn partial_cleanup_exits_unsuccessfully_and_counts_other_removals() {
    use std::os::windows::fs::OpenOptionsExt;
    let fixture = Fixture::new();
    let target = fixture.target("target");
    let locked = fixture.write("target/locked", "locked");
    let other = fixture.write("target/unlocked", "other");
    let handle = File::options()
        .read(true)
        .share_mode(0)
        .open(&locked)
        .unwrap();
    let result = report(fixture.run(["-y", "--format", "json"]), 1);
    assert_eq!(result["targets"][0]["status"], "failed");
    assert_eq!(result["removed_bytes"], 5);
    assert!(locked.exists());
    assert!(!other.exists());
    drop(handle);
    let retry = report(fixture.run(["-y", "--format", "json"]), 0);
    assert_eq!(retry["removed_bytes"], CARGO_TAG.len() + 6);
    assert!(!target.exists());
}

#[cfg(windows)]
#[test]
fn a_locked_secondary_marker_leaves_the_marker_that_verified_the_target() {
    use std::os::windows::fs::OpenOptionsExt;
    let fixture = Fixture::new();
    let target = fixture.target("custom-cache");
    let secondary = fixture.write("custom-cache/.rustc_info.json", "{}");
    let artifact = fixture.write("custom-cache/artifact", "cache");
    let lock = File::options()
        .read(true)
        .share_mode(0)
        .open(secondary)
        .unwrap();
    let arguments = ["-y", "--format", "json", "--target-dir", "custom-cache"];

    let partial = report(fixture.run(arguments), 1);
    assert_eq!(partial["removed_bytes"], 5);
    assert!(!artifact.exists());
    assert!(target.join("CACHEDIR.TAG").is_file());
    drop(lock);
    let retry = report(fixture.run(arguments), 0);
    assert_eq!(retry["removed_bytes"], CARGO_TAG.len() + 2);
    assert!(!target.exists());
}

#[cfg(unix)]
#[test]
fn linked_markers_do_not_verify_and_kept_bundles_may_contain_links() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let fixture = Fixture::new();
    let foreign = fixture.write("foreign-tag", CARGO_TAG);
    fs::create_dir(fixture.0.join("target")).unwrap();
    symlink(&foreign, fixture.0.join("target/CACHEDIR.TAG")).unwrap();
    let result = report(fixture.run(["-n", "--format", "json"]), 0);
    assert!(result["targets"].as_array().unwrap().is_empty());

    fixture.target("verified/target");
    let app = fixture.write("verified/target/release/app", "program");
    fs::set_permissions(&app, fs::Permissions::from_mode(0o755)).unwrap();
    fixture.write("verified/target/release/bundle/resources", "keep");
    symlink(
        &foreign,
        fixture.0.join("verified/target/release/bundle/link"),
    )
    .unwrap();
    let artifact = fixture.write("verified/target/release/cache", "cache");
    let external_link = fixture.0.join("verified/target/release/link");
    symlink(&foreign, &external_link).unwrap();
    report(fixture.run(["-k", "-y", "--format", "json"]), 1);
    assert!(artifact.exists());
    fs::remove_file(external_link).unwrap();
    report(fixture.run(["-k", "-y", "--format", "json"]), 0);
    assert!(app.exists() && foreign.exists());
    assert!(!artifact.exists());
}
