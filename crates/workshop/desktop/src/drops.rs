//! The `runvil:file-drop` dispatch shared by both drop paths: the
//! Windows WebView2 web-message bridge (`bridge`) and Tauri's own
//! drag-drop window event everywhere else.
//!
//! The page grants each path through the workspace HTTP API; the app never
//! reads file bytes merely because a file was dragged onto the window.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use tauri::WebviewWindow;

/// Renders a dropped OS path for the browser event: the path's own text
/// with any Windows verbatim (`\\?\`) prefix stripped, so the page hands
/// the workspace API the same spelling Explorer shows. The verbatim UNC
/// form (`\\?\UNC\server\share`) collapses to the plain UNC spelling
/// (`\\server\share`). Separators stay native - the workspace server runs
/// on this same machine and canonicalizes whatever it receives.
#[must_use]
fn normalize_dropped_path(path: &Path) -> Cow<'_, str> {
    match path.to_string_lossy() {
        Cow::Borrowed(text) => {
            if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
                Cow::Owned(format!(r"\\{unc}"))
            } else if let Some(stripped) = text.strip_prefix(r"\\?\") {
                Cow::Borrowed(stripped)
            } else {
                Cow::Borrowed(text)
            }
        }
        Cow::Owned(mut text) => {
            if text.starts_with(r"\\?\UNC\") {
                text.replace_range(..r"\\?\UNC\".len(), r"\\");
            } else if text.starts_with(r"\\?\") {
                text.drain(..r"\\?\".len());
            }
            Cow::Owned(text)
        }
    }
}

/// Dispatches the `runvil:file-drop` event with the normalized
/// dropped paths. The page listens for the event and grants each path
/// through the workspace HTTP API.
pub(crate) fn dispatch_file_drop(window: &WebviewWindow, paths: &[PathBuf]) {
    let normalized: Vec<Cow<'_, str>> = paths
        .iter()
        .map(|path| normalize_dropped_path(path))
        .collect();
    let detail = match serde_json::to_string(&normalized) {
        Ok(detail) => detail,
        Err(error) => {
            eprintln!("could not encode the dropped paths: {error}");
            return;
        }
    };
    let script = format!(
        "window.dispatchEvent(new CustomEvent(\"runvil:file-drop\", {{detail: {{paths: {detail}}}}}));"
    );
    if let Err(error) = window.eval(&script) {
        eprintln!("could not dispatch the file-drop event: {error}");
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::normalize_dropped_path;

    // `None` means the path passes through unchanged.
    const CASES: &[(&str, &str, Option<&str>)] = &[
        ("plain", r"C:\Users\Vinnie\Documents\project", None),
        (
            "spaces",
            r"C:\Users\Vinnie\My Documents\file name.txt",
            None,
        ),
        (
            "unicode",
            "C:\\Users\\Vinnie\\caf\u{e9} \u{4e2d}\u{6587}.txt",
            None,
        ),
        ("drive dir", r"D:\src\runvil\crates", None),
        ("plain unc", r"\\server\share\file.txt", None),
        ("posix", "/home/vinnie/project/file.txt", None),
        (
            "verbatim",
            r"\\?\C:\Users\Vinnie\file.txt",
            Some(r"C:\Users\Vinnie\file.txt"),
        ),
        (
            "verbatim unicode",
            "\\\\?\\D:\\src\\caf\u{e9}.txt",
            Some("D:\\src\\caf\u{e9}.txt"),
        ),
        (
            "verbatim unc",
            r"\\?\UNC\server\share\file.txt",
            Some(r"\\server\share\file.txt"),
        ),
    ];

    #[test]
    fn dropped_path_normalization_cases() {
        for &(label, input, expected) in CASES {
            assert_eq!(
                normalize_dropped_path(Path::new(input)),
                expected.unwrap_or(input),
                "{label}: {input}"
            );
        }
    }
}
