//! Office Open XML detection (ZIP container + extension) and the BiteFoundry app that opens it.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Returns the BiteFoundry app (`docx`, `xlsx` or `pptx`) for an Office Open XML file name.
pub fn office_app(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "docx" | "docm" => Some("docx"),
        "xlsx" | "xlsm" => Some("xlsx"),
        "pptx" | "pptm" => Some("pptx"),
        _ => None,
    }
}

/// `true` for a ZIP container (`PK\x03\x04`) named like an Office Open XML document.
pub fn is_office(name: Option<&str>, bytes: &[u8]) -> bool {
    bytes.starts_with(b"PK\x03\x04") && name.and_then(office_app).is_some()
}

/// The installed app `bin`: searched on `PATH` (as `.exe`, `.cmd` or `.ps1` on Windows, where
/// the npm global directory `%APPDATA%\npm` is searched too).
pub fn find_app(bin: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    let extensions: &[&str] = if cfg!(windows) {
        dirs.extend(std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("npm")));
        &["exe", "cmd", "ps1"]
    } else {
        &[""]
    };
    dirs.iter()
        .flat_map(|dir| {
            extensions
                .iter()
                .map(move |ext| dir.join(bin).with_extension(ext))
        })
        .find(|path| path.is_file())
}

/// The command that opens `file` with the app at `bin`; a PowerShell shim runs through
/// `powershell -File`.
pub fn app_command(bin: &Path, file: &Path) -> Command {
    let mut command = if bin
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ps1"))
    {
        let mut shell = Command::new("powershell");
        shell.args(["-NoProfile", "-File"]).arg(bin);
        shell
    } else {
        Command::new(bin)
    };
    command.arg(file);
    command
}
