//! Locates a local Edge, Chrome, Chromium or Brave executable.

use anyhow::{Result, bail};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

const NOT_FOUND: &str = "no Edge, Chrome, Chromium or Brave browser found; \
set PREVIEW_BROWSER to the absolute path of one";

/// The browser to launch: `PREVIEW_BROWSER` when set, otherwise the first standard install.
pub fn find_browser() -> Result<PathBuf> {
    if let Some(value) = std::env::var_os("PREVIEW_BROWSER") {
        return browser_override(&value);
    }
    candidates()
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| anyhow::anyhow!(NOT_FOUND))
}

/// `PREVIEW_BROWSER` names one executable file by absolute path: never split into arguments,
/// never resolved against the current (document) directory.
fn browser_override(value: &OsStr) -> Result<PathBuf> {
    let path = Path::new(value);
    if value.is_empty() {
        bail!("PREVIEW_BROWSER is empty; set it to the absolute path of an Edge/Chrome executable");
    }
    if !path.is_absolute() {
        bail!(
            "PREVIEW_BROWSER must be an absolute path: {}",
            path.display()
        );
    }
    if !path.is_file() {
        bail!(
            "PREVIEW_BROWSER is not an executable file: {}",
            path.display()
        );
    }
    Ok(path.to_path_buf())
}

#[cfg(windows)]
fn candidates() -> Vec<PathBuf> {
    const APPS: [&str; 4] = [
        r"Microsoft\Edge\Application\msedge.exe",
        r"Google\Chrome\Application\chrome.exe",
        r"Chromium\Application\chrome.exe",
        r"BraveSoftware\Brave-Browser\Application\brave.exe",
    ];
    let roots: Vec<PathBuf> = ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .collect();
    APPS.iter()
        .flat_map(|app| roots.iter().map(move |root| root.join(app)))
        .collect()
}

#[cfg(target_os = "macos")]
fn candidates() -> Vec<PathBuf> {
    [
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn candidates() -> Vec<PathBuf> {
    const NAMES: [&str; 5] = [
        "microsoft-edge",
        "google-chrome",
        "chromium",
        "chromium-browser",
        "brave-browser",
    ];
    let mut dirs: Vec<PathBuf> = ["/usr/bin", "/usr/local/bin", "/snap/bin"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    if let Some(path) = std::env::var_os("PATH") {
        // Relative PATH entries would resolve against the current directory.
        dirs.extend(std::env::split_paths(&path).filter(|dir| dir.is_absolute()));
    }
    NAMES
        .iter()
        .flat_map(|name| dirs.iter().map(move |dir| dir.join(name)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_rejects_empty_relative_directory_and_missing() {
        let err = |v: &OsStr| browser_override(v).unwrap_err().to_string();
        assert!(err(OsStr::new("")).contains("empty"));
        assert!(err(OsStr::new("msedge.exe")).contains("absolute"));
        assert!(err(OsStr::new("bin/chrome --no-sandbox")).contains("absolute"));
        let dir = std::env::temp_dir();
        assert!(err(dir.as_os_str()).contains("not an executable file"));
        let missing = dir.join("preview-cdp-no-such-browser.exe");
        assert!(err(missing.as_os_str()).contains("not an executable file"));
    }

    #[test]
    fn override_accepts_an_absolute_file() {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(browser_override(exe.as_os_str()).unwrap(), exe);
    }
}
