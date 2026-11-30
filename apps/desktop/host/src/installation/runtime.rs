use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use sha2::{Digest, Sha256};

use super::Failure;

/// The runtime is the official npm package, installed from the official registry.
const NODE_VERSION: &str = "24.22.2";
const JOUZU_VERSION: &str = "0.2.5";
const NODE_BASE: &str = "https://nodejs.org/dist";
const LOCKFILE: &str = "4.1.2";
const MAX_ARCHIVE: u64 = 192 * 1024 * 1024;
const MAX_TEXT: u64 = 2 * 1024 * 1024;
const BOOTSTRAP: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../packaging/desktop/bootstrap.mjs"
));
const CONTROL: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../packaging/desktop/control.mjs"
));
const APP_MANIFEST: &str = "{\n  \"name\": \"jouzu-desktop-runtime\",\n  \"private\": true\n}\n";

type Progress<'a> = &'a dyn Fn(serde_json::Value);

/// Runtime install children are console programs. On Windows they must not
/// create a console window over the onboarding screen.
fn hidden(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    #[cfg(not(windows))]
    let _ = command;
}

fn http(url: &str, limit: u64) -> Result<Vec<u8>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|error| format!("Could not start the download: {error}"))?;
    let response = client
        .get(url)
        .send()
        .map_err(|error| format!("Could not download {url}: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("Download failed with HTTP {} for {url}", response.status()));
    }
    let mut bytes = Vec::new();
    response
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Could not read {url}: {error}"))?;
    if bytes.len() as u64 > limit {
        return Err(format!("{url} is larger than the allowed size."));
    }
    Ok(bytes)
}

/// A download that reports its byte count, so the prepare screen has a real bar.
fn http_stream(url: &str, limit: u64, phase: &str, progress: Progress) -> Result<Vec<u8>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|error| format!("Could not start the download: {error}"))?;
    let mut response = client
        .get(url)
        .send()
        .map_err(|error| format!("Could not download {url}: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("Download failed with HTTP {} for {url}", response.status()));
    }
    let total = response.content_length();
    let mut bytes = Vec::new();
    let mut downloaded = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    let mut reported = 0u64;
    progress(serde_json::json!({ "phase": phase, "downloaded": 0, "total": total }));
    loop {
        let read = response
            .read(&mut buffer)
            .map_err(|error| format!("Could not read {url}: {error}"))?;
        if read == 0 {
            break;
        }
        downloaded += read as u64;
        if downloaded > limit {
            return Err(format!("{url} is larger than the allowed size."));
        }
        bytes.extend_from_slice(&buffer[..read]);
        if downloaded - reported >= 256 * 1024 {
            reported = downloaded;
            progress(serde_json::json!({ "phase": phase, "downloaded": downloaded, "total": total }));
        }
    }
    progress(serde_json::json!({ "phase": phase, "downloaded": downloaded, "total": total }));
    Ok(bytes)
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn archive_name() -> String {
    #[cfg(windows)]
    return format!("node-v{NODE_VERSION}-win-x64.zip");
    #[cfg(target_os = "macos")]
    return format!("node-v{NODE_VERSION}-darwin-arm64.tar.gz");
    #[cfg(all(unix, not(target_os = "macos")))]
    return format!("node-v{NODE_VERSION}-linux-x64.tar.gz");
}

/// The Node executable inside the managed runtime: `node.exe` on Windows, `bin/node`
/// in the official Unix tarball.
pub fn node_executable(root: &Path) -> PathBuf {
    let directory = root.join("runtime").join("node");
    if cfg!(windows) {
        directory.join("node.exe")
    } else {
        directory.join("bin").join("node")
    }
}

fn digest_for(shasums: &str, name: &str) -> Option<String> {
    shasums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let digest = parts.next()?;
        let file = parts.next()?;
        (file == name && digest.len() == 64 && digest.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| digest.to_ascii_lowercase())
    })
}

fn tar_exe() -> PathBuf {
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        return root.join("System32").join("tar.exe");
    }
    #[cfg(not(windows))]
    return PathBuf::from("tar");
}

fn extract(archive: &Path, directory: &Path) -> Result<(), String> {
    let mut command = Command::new(tar_exe());
    command.arg("-xf").arg(archive).arg("-C").arg(directory);
    hidden(&mut command);
    let status = command
        .status()
        .map_err(|error| format!("Could not start the extractor: {error}"))?;
    if !status.success() {
        return Err("The downloaded archive could not be extracted.".into());
    }
    Ok(())
}

/// Node is the one thing the npm package cannot bring itself.
fn version_matches(actual: &str) -> bool {
    actual.trim() == format!("v{NODE_VERSION}")
}

fn ensure_node(managed: &Path, progress: Progress) -> Result<PathBuf, String> {
    let node = managed.join("runtime").join("node");
    let executable = node_executable(managed);
    if executable.is_file() {
        // A Node folder is kept only when it is whole: the right version, and
        // the npm it ships with (a cleanup can leave node.exe alone; the runtime
        // could then never be installed again).
        if node_whole(managed) {
            return Ok(executable);
        }
        // A runtime provisioned by an older build keeps its Node; replace it so a
        // security release is not left behind. An incomplete one is replaced too.
        std::fs::remove_dir_all(&node).map_err(|error| format!("Could not replace the old Node runtime: {error}"))?;
    }
    let name = archive_name();
    let shasums = http(&format!("{NODE_BASE}/v{NODE_VERSION}/SHASUMS256.txt"), MAX_TEXT)?;
    let text = String::from_utf8(shasums).map_err(|_| "The Node checksum file is not text.")?;
    let expected = digest_for(&text, &name).ok_or("The Node checksum file does not list this build.")?;
    let bytes = http_stream(&format!("{NODE_BASE}/v{NODE_VERSION}/{name}"), MAX_ARCHIVE, "node", progress)?;
    if sha256(&bytes) != expected {
        return Err("The Node download does not match its published checksum.".into());
    }
    let staging = managed.join("install-node.tmp");
    if staging.exists() {
        std::fs::remove_dir_all(&staging).map_err(|error| error.to_string())?;
    }
    std::fs::create_dir_all(&staging).map_err(|error| error.to_string())?;
    let archive = staging.join(&name);
    std::fs::write(&archive, &bytes).map_err(|error| error.to_string())?;
    extract(&archive, &staging)?;
    let extracted = std::fs::read_dir(&staging)
        .map_err(|error| error.to_string())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.is_dir() && path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("node-v")))
        .ok_or("The Node archive did not contain a runtime folder.")?;
    std::fs::create_dir_all(node.parent().unwrap()).map_err(|error| error.to_string())?;
    std::fs::rename(&extracted, &node).map_err(|error| format!("Could not install Node: {error}"))?;
    let _ = std::fs::remove_dir_all(&staging);
    Ok(executable)
}

/// npm lifecycle scripts invoke `node` by name. On a clean machine the Node we
/// just unpacked is not on the user's PATH, and npm does not add it for the
/// scripts it spawns, so the installer child gets the same PATH the runtime
/// bootstrap gives a session: the bundled Node first, then the app's shims.
fn installer_path(node: &Path, app: &Path) -> Result<std::ffi::OsString, String> {
    let node_directory = node.parent().ok_or("The Node executable has no directory.")?;
    let mut paths = vec![
        node_directory.to_path_buf(),
        app.join("node_modules").join(".bin"),
    ];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    std::env::join_paths(paths)
        .map_err(|error| format!("Could not prepare the package installer environment: {error}"))
}

/// npm's entry point inside a Node distribution, beside its executable.
fn npm_cli(node: &Path) -> PathBuf {
    if cfg!(windows) {
        node.parent()
            .unwrap()
            .join("node_modules")
            .join("npm")
            .join("bin")
            .join("npm-cli.js")
    } else {
        node.parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("lib")
            .join("node_modules")
            .join("npm")
            .join("bin")
            .join("npm-cli.js")
    }
}

fn npm_install(node: &Path, app: &Path, progress: Progress) -> Result<(), Failure> {
    let npm = npm_cli(node);
    if !npm.is_file() {
        return Err("The Node package does not carry npm.".to_string().into());
    }
    std::fs::create_dir_all(app).map_err(|error| error.to_string())?;
    if !app.join("package.json").is_file() {
        std::fs::write(app.join("package.json"), APP_MANIFEST).map_err(|error| error.to_string())?;
    }
    progress(serde_json::json!({ "phase": "packages" }));
    let path = installer_path(node, app)?;
    let mut command = Command::new(node);
    command
        .arg(&npm)
        .arg("install")
        .arg(format!("jouzu@{JOUZU_VERSION}"))
        .arg(format!("proper-lockfile@{LOCKFILE}"))
        .arg("--omit=dev")
        .arg("--no-audit")
        .arg("--no-fund")
        .env("PATH", path)
        .current_dir(app);
    hidden(&mut command);
    let output = command
        .output()
        .map_err(|_| "Could not start the package installation.".to_string())?;
    if !output.status.success() {
        let managed = app.parent().unwrap_or(app);
        return Err(npm_failure(&String::from_utf8_lossy(&output.stderr), cfg!(windows), managed));
    }
    // The package ships its patched dependencies nested; the desktop's control
    // service loads them from the app's node_modules, as the prepared prefix does.
    flatten(&app.join("node_modules"))?;
    Ok(())
}

/// What npm said when an installation failed: its error code, the operation
/// and the file it was working on, never the path of its own log. A setup step
/// Windows could not start in a folder that deep is the path-length failure.
fn npm_failure(stderr: &str, windows: bool, managed: &Path) -> Failure {
    let field = |name: &str| {
        stderr.lines().find_map(|line| {
            let rest = line.trim().strip_prefix("npm error ")?.strip_prefix(name)?;
            rest.starts_with(' ').then(|| rest.trim().to_string())
        })
    };
    let (code, syscall, path) = (field("code"), field("syscall"), field("path"));
    if let (true, Some(syscall), Some(path)) = (windows, syscall.as_deref(), path.as_deref()) {
        if let Some(failure) = super::room::spawn_too_long(managed, syscall, path) {
            return failure;
        }
    }
    let said = [code.clone(), syscall.clone(), path.clone()].into_iter().flatten().collect::<Vec<_>>();
    let message = if !said.is_empty() {
        format!("The runtime packages could not be installed (npm: {}).", said.join(", "))
    } else {
        let last = stderr
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.contains("A complete log of this run can be found in"))
            .last()
            .map(|line| line.strip_prefix("npm error ").unwrap_or(line).trim());
        match last {
            Some(line) if !line.is_empty() => format!("The runtime packages could not be installed: {line}"),
            _ => "The runtime packages could not be installed.".to_string(),
        }
    };
    Failure {
        code: super::NPM_FAILED,
        params: serde_json::json!({ "npmCode": code, "syscall": syscall, "path": path }),
        message,
    }
}

fn flatten(node_modules: &Path) -> Result<(), String> {
    let nested = node_modules.join("jouzu").join("node_modules");
    if !nested.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(&nested).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        if name == ".bin" {
            continue;
        }
        let target = node_modules.join(&name);
        let kind = entry.file_type().map_err(|error| error.to_string())?;
        if kind.is_dir() {
            if target.exists() {
                std::fs::remove_dir_all(&target).map_err(|error| error.to_string())?;
            }
            std::fs::rename(entry.path(), &target).map_err(|error| format!("Could not lay out the runtime packages: {error}"))?;
        } else if kind.is_file() && !target.exists() {
            std::fs::copy(entry.path(), &target).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn installed_version(app: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(app.join("node_modules/jouzu/package.json"))
        .map_err(|_| "The installed package is missing its metadata.")?;
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|_| "The installed package metadata is invalid.")?;
    value
        .get("version")
        .and_then(|item| item.as_str())
        .map(str::to_string)
        .ok_or_else(|| "The installed package has no version.".to_string())
}

fn check_health(managed: &Path, home: &Path, node: &Path) -> Result<(), String> {
    let bootstrap = managed.join("app").join("bootstrap.mjs");
    std::fs::create_dir_all(home).map_err(|error| error.to_string())?;
    let mut command = Command::new(node);
    command
        .arg(&bootstrap)
        .arg("--version")
        .env("JOUZU_HOME", home)
        .env("JOUZU_NO_UPDATE", "1")
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH");
    hidden(&mut command);
    let output = command
        .output()
        .map_err(|_| "The installed runtime did not start.".to_string())?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("").trim();
        return Err(if detail.is_empty() {
            "The installed runtime did not start.".to_string()
        } else {
            format!("The installed runtime did not start: {detail}")
        });
    }
    Ok(())
}

/// The setup service is what onboarding talks to next, so it must answer.
fn check_control(managed: &Path, home: &Path, node: &Path) -> Result<(), String> {
    let mut command = Command::new(node);
    command
        .arg("--input-type=module")
        .arg("--eval")
        .arg(CONTROL)
        .arg("--")
        .arg(managed)
        .arg(managed.join("app"))
        .env("JOUZU_HOME", home)
        .env("JOUZU_NO_UPDATE", "1")
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hidden(&mut command);
    let mut child = command
        .spawn()
        .map_err(|_| "The installed runtime did not answer the setup service.".to_string())?;
    child
        .stdin
        .take()
        .ok_or("The setup service did not accept its request.")?
        .write_all(br#"{"action":"status"}"#)
        .map_err(|_| "The setup service did not accept its request.".to_string())?;
    let output = child
        .wait_with_output()
        .map_err(|_| "The setup service did not answer.".to_string())?;
    if !output.status.success() {
        return Err("The installed runtime did not answer the setup service.".into());
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| "The setup service answered in an unknown form.".to_string())?;
    if let Some(error) = value.get("error").and_then(|item| item.as_str()) {
        return Err(format!("The installed runtime cannot read its configuration: {error}"));
    }
    Ok(())
}

/// Install Node and the official npm package, refusing to touch a working install.
fn install_runtime(managed: &Path, home: &Path, progress: Progress) -> Result<String, Failure> {
    let app = managed.join("app");
    if app.join("bootstrap.mjs").is_file() {
        return Err(Failure::from("A runtime is already installed. Update it instead.".to_string()));
    }
    // A previous failed attempt may have left the app directory without an entry script.
    if app.exists() {
        std::fs::remove_dir_all(&app).map_err(|error| format!("Could not clear the previous attempt: {error}"))?;
    }
    let node = ensure_node(managed, progress)?;
    npm_install(&node, &app, progress)?;
    progress(serde_json::json!({ "phase": "verify" }));
    std::fs::write(app.join("bootstrap.mjs"), BOOTSTRAP).map_err(|error| error.to_string())?;
    let version = installed_version(&app)?;
    if let Err(error) = check_health(managed, home, &node).and_then(|_| check_control(managed, home, &node)) {
        let _ = std::fs::remove_dir_all(&app);
        return Err(error.into());
    }
    Ok(version)
}

/// Whether the installed entry script is this build's. The host owns it (ADR 0029):
/// an install made by an earlier build keeps that build's script until the host
/// writes its own (#268: the earlier one rewrote the runtime's settings at every start).
pub fn bootstrap_current(managed: &Path) -> bool {
    std::fs::read(managed.join("app").join("bootstrap.mjs")).is_ok_and(|bytes| bytes == BOOTSTRAP.as_bytes())
}

/// Write this build's entry script over an earlier one: a new file renamed into
/// place, so a runtime or `jz` starting at that moment reads one or the other whole.
fn write_bootstrap(app: &Path) -> Result<(), String> {
    let target = app.join("bootstrap.mjs");
    if std::fs::read(&target).is_ok_and(|bytes| bytes == BOOTSTRAP.as_bytes()) {
        return Ok(());
    }
    let staged = app.join(format!("bootstrap.mjs.{:016x}.tmp", rand::random::<u64>()));
    std::fs::write(&staged, BOOTSTRAP)
        .and_then(|_| std::fs::rename(&staged, &target))
        .map_err(|error| {
            let _ = std::fs::remove_file(&staged);
            format!("Could not update the runtime's entry script: {error}")
        })
}

/// The runtime version this desktop build requires.
pub fn expected_version() -> &'static str {
    JOUZU_VERSION
}

/// Install Node, the official npm package and the tools the workspace needs.
/// `managed` holds the installation (Node, app, tools); `home` is Jouzu's data
/// home, where the desktop's extensions go.
pub fn install(managed: &Path, home: &Path, progress: Progress) -> Result<String, Failure> {
    super::room::check(managed)?;
    // The app may already be installed while its Node is old; replace Node first.
    let node = ensure_node(managed, progress)?;
    let app = managed.join("app");
    let version = if app.join("bootstrap.mjs").is_file() {
        let installed = installed_version(&app)?;
        write_bootstrap(&app)?;
        if installed == JOUZU_VERSION {
            installed
        } else {
            // Desktop updates replace the app, not the managed runtime. Install the
            // pinned package into the existing app so an app update can move 0.2.4 → 0.2.5.
            progress(serde_json::json!({ "phase": "packages" }));
            npm_install(&node, &app, progress)?;
            check_health(managed, home, &node).and_then(|_| check_control(managed, home, &node))?;
            let updated = installed_version(&app)?;
            if updated != JOUZU_VERSION {
                return Err(format!("The runtime update left version {updated}; expected {JOUZU_VERSION}.").into());
            }
            updated
        }
    } else {
        install_runtime(managed, home, progress)?
    };
    install_tools(managed, progress)?;
    super::extensions::ensure(home)?;
    Ok(version)
}

/// The tool components are part of the same install, not a menu.
fn install_tools(managed: &Path, progress: Progress) -> Result<(), String> {
    #[cfg(windows)]
    {
        progress(serde_json::json!({ "phase": "tools", "tool": "git" }));
        super::tools::install_git(managed)?;
        progress(serde_json::json!({ "phase": "tools", "tool": "terminal" }));
        super::tools::install_terminal(managed)?;
    }
    #[cfg(not(windows))]
    let _ = (managed, progress);
    Ok(())
}

/// The installed package's version, when the app is there.
pub fn app_version(managed: &Path) -> Option<String> {
    let app = managed.join("app");
    app.join("bootstrap.mjs").is_file().then(|| installed_version(&app).ok()).flatten()
}

/// What `node --version` prints for the managed Node, when it runs.
pub fn node_version(managed: &Path) -> Option<String> {
    let executable = node_executable(managed);
    if !executable.is_file() {
        return None;
    }
    let mut command = Command::new(executable);
    command.arg("--version");
    hidden(&mut command);
    let output = command.output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|text| !text.is_empty())
}

/// Whether the pinned Node is installed with the npm it ships with.
pub fn node_whole(managed: &Path) -> bool {
    node_version(managed).is_some_and(|version| version_matches(&version))
        && npm_cli(&node_executable(managed)).is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_pinned_node_version_is_accepted() {
        assert!(version_matches(&format!("v{NODE_VERSION}")));
        assert!(!version_matches("v24.19.0"));
        assert!(!version_matches(""));
    }

    #[test]
    fn a_shasums_file_names_the_build_it_pins() {
        let text = "abc  other.zip\n0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  node-v24.22.1-win-x64.zip\n";
        assert_eq!(
            digest_for(text, "node-v24.22.1-win-x64.zip").as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(digest_for(text, "missing.zip"), None);
    }

    #[test]
    fn the_package_installer_puts_the_bundled_node_before_the_existing_path() {
        let root = tempfile::tempdir().unwrap();
        let node = node_executable(root.path());
        let app = root.path().join("app");
        let path = installer_path(&node, &app).unwrap();
        let entries: Vec<_> = std::env::split_paths(&path).collect();
        assert_eq!(entries[0], node.parent().unwrap());
        assert_eq!(entries[1], app.join("node_modules/.bin"));
    }

    /// The end of npm's output from a failed first run on Windows (#270), in a deep folder.
    const NPM_SPAWN_FAILURE: &str = "npm error code ENOENT
npm error syscall spawn C:\\WINDOWS\\system32\\cmd.exe
npm error path C:\\Users\\someone\\Documents\\Projects\\Jouzu Desktop data\\a-data-folder-chosen-in-a-deeply-nested-place-a-data-folder-chosen-in-a-deeply-nested-place-a-dat\\app\\node_modules\\jouzu\\node_modules\\@earendil-works\\pi-ai\\node_modules\\@google\\genai\\node_modules\\protobufjs
npm error errno -4058
npm error enoent spawn C:\\WINDOWS\\system32\\cmd.exe ENOENT
npm error enoent This is related to npm not being able to find a file.
npm error enoent
npm error A complete log of this run can be found in: C:\\Users\\someone\\AppData\\Local\\npm-cache\\_logs\\debug-0.log
";

    #[test]
    fn a_setup_step_in_a_folder_too_deep_for_windows_is_the_path_length_failure() {
        let managed = Path::new(r"C:\Users\someone\Documents\Projects\Jouzu Desktop data\a-data-folder-chosen-in-a-deeply-nested-place-a-data-folder-chosen-in-a-deeply-nested-place-a-dat");
        let failure = npm_failure(NPM_SPAWN_FAILURE, true, managed);
        assert_eq!(failure.code, super::super::PATH_TOO_LONG);
        assert_eq!(failure.params["part"], "packages");
        assert_eq!(failure.params["needed"], 261);
        assert_eq!(failure.params["limit"], 258);
        assert!(failure.message.contains("shorter path"), "{}", failure.message);
        assert!(!failure.message.contains("A complete log"), "{}", failure.message);
    }

    #[test]
    fn an_npm_failure_names_its_code_operation_and_file_never_its_log() {
        let managed = Path::new("/managed");
        let failure = npm_failure(NPM_SPAWN_FAILURE, false, managed);
        assert_eq!(failure.code, super::super::NPM_FAILED);
        assert_eq!(failure.params["npmCode"], "ENOENT");
        assert!(failure.message.starts_with("The runtime packages could not be installed (npm: ENOENT, spawn "), "{}", failure.message);
        assert!(!failure.message.contains("A complete log"), "{}", failure.message);
        let short = "npm error code E404\nnpm error 404 Not Found - GET https://registry.npmjs.org/jouzu\nnpm error A complete log of this run can be found in: x.log\n";
        assert_eq!(npm_failure(short, true, managed).message, "The runtime packages could not be installed (npm: E404).");
        assert_eq!(
            npm_failure("npm error network request failed\nnpm error A complete log of this run can be found in: x.log\n", true, managed).message,
            "The runtime packages could not be installed: network request failed"
        );
    }

    #[test]
    fn a_working_install_is_never_replaced() {
        let managed = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(managed.path().join("app")).unwrap();
        std::fs::write(managed.path().join("app/bootstrap.mjs"), b"existing").unwrap();
        let error = install_runtime(managed.path(), &managed.path().join("data"), &|_| {}).unwrap_err();
        assert!(error.message.contains("already installed"), "{}", error.message);
        assert_eq!(std::fs::read(managed.path().join("app/bootstrap.mjs")).unwrap(), b"existing");
    }

    /// #268: an entry script written by an earlier build is replaced by this
    /// build's, and only when it differs.
    #[test]
    fn an_earlier_entry_script_is_replaced_by_this_builds() {
        let managed = tempfile::tempdir().unwrap();
        let app = managed.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("bootstrap.mjs"), b"earlier").unwrap();
        assert!(!bootstrap_current(managed.path()));
        write_bootstrap(&app).unwrap();
        assert!(bootstrap_current(managed.path()));
        let written = std::fs::metadata(app.join("bootstrap.mjs")).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        write_bootstrap(&app).unwrap();
        assert_eq!(std::fs::metadata(app.join("bootstrap.mjs")).unwrap().modified().unwrap(), written);
        assert_eq!(std::fs::read_dir(&app).unwrap().count(), 1, "no staged file is left");
    }

    /// The real thing: Node from nodejs.org and jouzu from the official npm registry.
    #[test]
    #[ignore]
    fn installs_the_official_runtime() {
        let managed = tempfile::tempdir().unwrap();
        let version = install_runtime(managed.path(), &managed.path().join("data"), &|_| {}).unwrap();
        assert!(node_executable(managed.path()).is_file());
        assert!(managed.path().join("app/bootstrap.mjs").is_file());
        assert!(managed.path().join("app/node_modules/jouzu/package.json").is_file());
        assert!(!version.is_empty(), "the installed package version is reported");
    }

    /// The stable release exam (#86) needs the official runtime in a folder of its
    /// own: `JOUZU_EXAM_MANAGED` names it. Run with `--ignored` by the workflow only.
    #[test]
    #[ignore]
    fn provisions_the_exam_runtime() {
        let Some(managed) = std::env::var_os("JOUZU_EXAM_MANAGED") else {
            eprintln!("skipped: JOUZU_EXAM_MANAGED is not set");
            return;
        };
        let managed = std::path::PathBuf::from(managed);
        std::fs::create_dir_all(&managed).unwrap();
        install_runtime(&managed, &managed.join("data"), &|_| {}).unwrap();
        assert!(node_executable(&managed).is_file());
        assert!(managed.join("app/bootstrap.mjs").is_file());
    }
}


