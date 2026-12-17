//! Office Open XML detection (ZIP container + extension) and the BiteFoundry app that opens it.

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
