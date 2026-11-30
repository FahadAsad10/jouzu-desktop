//! Whether the installation folder leaves room for what is installed in it,
//! checked before anything is downloaded (#270).
//!
//! Two Windows limits apply to an installation, whatever the folder:
//!
//! - Git Bash is extracted by PortableGit's own extractor, which refuses a
//!   file path longer than [`MAX_PATH`]. Its deepest file is a fact of the
//!   pinned archive, kept next to its digest in `git-environment.ps1`.
//! - npm runs each package's setup script with the package's folder as the
//!   current folder, and Windows starts no program in a current folder longer
//!   than [`MAX_FOLDER`]. The deepest such folder is a fact of the pinned
//!   runtime ([`DEEPEST_SETUP_FOLDER`]).
//!
//! Node's archive is extracted by the system's `tar`, and npm and Node write
//! files through long-path names, so neither is limited by the folder.

use std::path::Path;

use serde_json::json;

use super::Failure;

/// The longest file path Windows allows a program that does not opt into long
/// paths (`MAX_PATH`, 260, less the terminating null).
pub const MAX_PATH: usize = 259;

/// The longest current folder Windows starts a program in (`MAX_PATH` less the
/// closing backslash and the terminating null).
pub const MAX_FOLDER: usize = 258;

/// The deepest folder npm runs a setup script in, below the installation
/// folder, for the runtime version this build pins. Measured on an
/// installation of that version: the deepest package with an `install`,
/// `preinstall` or `postinstall` script. A test ties it to the pinned version,
/// so a version change measures it again.
pub const DEEPEST_SETUP_FOLDER: (&str, &str) = (
    "0.2.5",
    r"app\node_modules\jouzu\node_modules\@earendil-works\pi-ai\node_modules\@google\genai\node_modules\protobufjs",
);

/// The Git Bash helper this build runs. Its pinned archive's deepest file and
/// its staging folder name are read from it, so the two checks cannot disagree.
const GIT_SCRIPT: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../packaging/desktop/git-environment.ps1"));

/// The staging folder `git-environment.ps1` extracts into, at its length
/// (`p-` and eight hex digits).
const GIT_STAGE: &str = "p-00000000";

/// The length of the deepest file in the pinned PortableGit archive, as
/// `git-environment.ps1` states it (`$longestEntry`).
fn git_longest_entry() -> usize {
    GIT_SCRIPT
        .lines()
        .find_map(|line| line.trim().strip_prefix("$longestEntry = ")?.trim().parse().ok())
        .expect("git-environment.ps1 states $longestEntry")
}

/// A path's length as Windows counts it (UTF-16 code units).
fn length(path: &Path) -> usize {
    path.as_os_str().to_string_lossy().encode_utf16().count()
}

fn too_long(part: &'static str, folder: &Path, needed: usize, limit: usize) -> Failure {
    let what = match part {
        "git-bash" => "Git Bash needs a file path",
        _ => "a runtime package's setup step needs a folder path",
    };
    Failure {
        code: super::PATH_TOO_LONG,
        params: json!({ "part": part, "folder": folder.to_string_lossy(), "needed": needed, "limit": limit }),
        message: format!(
            "The installation folder's path is too long: {what} of {needed} characters there, and Windows allows {limit}. Use an installation folder with a shorter path. Folder: {}",
            folder.to_string_lossy()
        ),
    }
}

/// What the installation under `managed` needs, checked on Windows only.
pub fn check(managed: &Path) -> Result<(), Failure> {
    if cfg!(windows) {
        check_windows(managed)
    } else {
        Ok(())
    }
}

fn check_windows(managed: &Path) -> Result<(), Failure> {
    let (_, deepest) = DEEPEST_SETUP_FOLDER;
    let packages = length(managed) + 1 + deepest.len();
    if packages > MAX_FOLDER {
        return Err(too_long("packages", managed, packages, MAX_FOLDER));
    }
    let stage = managed.join("runtime").join("git").join(GIT_STAGE);
    let git = length(&stage) + 1 + git_longest_entry();
    if git > MAX_PATH {
        return Err(too_long("git-bash", managed, git, MAX_PATH));
    }
    Ok(())
}

/// npm's own report of a setup step it could not start because its folder is
/// longer than Windows allows: the same failure as [`check`], found late (a
/// runtime whose deepest folder was not measured).
pub fn spawn_too_long(managed: &Path, syscall: &str, folder: &str) -> Option<Failure> {
    let needed = folder.encode_utf16().count();
    (syscall.starts_with("spawn") && needed > MAX_FOLDER).then(|| too_long("packages", managed, needed, MAX_FOLDER))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_deepest_setup_folder_is_measured_for_the_pinned_runtime() {
        assert_eq!(DEEPEST_SETUP_FOLDER.0, super::super::runtime::expected_version());
        assert_eq!(DEEPEST_SETUP_FOLDER.1.len(), 108);
    }

    #[test]
    fn the_git_bash_need_is_read_from_the_script_it_runs() {
        assert_eq!(git_longest_entry(), 85);
        // The script names its stage `p-` and eight hex digits, as measured here.
        assert!(GIT_SCRIPT.contains("$stageName = 'p-' + [guid]::NewGuid().ToString('N').Substring(0, 8)"));
    }

    /// A folder of `length` characters, as on Windows (`\` separators).
    fn folder(length: usize) -> PathBuf {
        let base = r"C:\Users\someone\";
        PathBuf::from(format!("{base}{}", "a".repeat(length - base.len())))
    }

    // Off Windows `Path::join` puts `/` between parts: the same length as `\`.
    #[test]
    fn a_folder_that_leaves_room_passes() {
        assert!(check_windows(&folder(100)).is_ok());
        // The deepest that fits: 149 + 1 + 108 = 258.
        assert!(check_windows(&folder(149)).is_ok());
        assert_eq!(check_windows(&folder(150)).unwrap_err().params["needed"], 259);
    }

    #[test]
    fn a_folder_too_deep_for_the_packages_is_refused_before_anything_is_downloaded() {
        // #270: the failing runs' installation folder was 151 characters long.
        let failure = check_windows(&folder(151)).unwrap_err();
        assert_eq!(failure.code, super::super::PATH_TOO_LONG);
        assert_eq!(failure.params["part"], "packages");
        assert_eq!(failure.params["needed"], 260);
        assert_eq!(failure.params["limit"], 258);
        assert!(failure.message.contains("shorter path"), "{}", failure.message);
    }

    #[test]
    fn npm_reporting_a_deep_setup_folder_is_the_same_failure() {
        let managed = folder(151);
        let deep = format!(r"{}\{}", managed.display(), DEEPEST_SETUP_FOLDER.1);
        let failure = spawn_too_long(&managed, r"spawn C:\WINDOWS\system32\cmd.exe", &deep).unwrap();
        assert_eq!(failure.code, super::super::PATH_TOO_LONG);
        assert_eq!(failure.params["needed"], 260);
        assert!(spawn_too_long(&managed, "open", &deep).is_none());
        assert!(spawn_too_long(&managed, "spawn", r"C:\short").is_none());
    }
}
