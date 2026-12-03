//! Litterbox (litterbox.catbox.moe): anonymous temporary file hosting, no
//! account. Files up to 1 GB, kept for 1, 12, 24 or 72 hours.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, bail};

use super::http::{self, Multipart, Progress};

const API: &str = "https://litterbox.catbox.moe/resources/internals/api.php";
pub const MAX_BYTES: u64 = 1000 * 1000 * 1000;
pub const HOURS: [u32; 4] = [1, 12, 24, 72];

/// Uploads `file`, kept for `hours`; returns its link.
pub fn upload(file: &Path, hours: u32, progress: &Arc<Progress>) -> Result<String> {
    let hours = if HOURS.contains(&hours) { hours } else { 72 };
    let agent = http::agent(concat!("Snag/", env!("CARGO_PKG_VERSION")));
    let (status, text) = Multipart::new()
        .text("reqtype", "fileupload")
        .text("time", &format!("{hours}h"))
        .post_file(&agent, API, "fileToUpload", file, "video/mp4", progress)?;
    let text = text.trim();
    if let Some(why) = refusal(status, text) {
        if status >= 500 {
            // The page itself is no use on screen, but may help in a log.
            log::warn!("Litterbox answered HTTP {status}: {}", http::snippet(text));
        }
        bail!("{why}");
    }
    Ok(text.to_string())
}

/// Why Litterbox's answer isn't a link, in words for the "Retry" button's
/// hover (None: it is one).
fn refusal(status: u16, text: &str) -> Option<String> {
    match status {
        200..300 if text.starts_with("https://") => None,
        // An error page from Litterbox's own server (since late October
        // 2026 often for every upload, from every app): nothing Snag or the
        // clip can change.
        500.. => Some(format!(
            "Litterbox isn't working right now: its server answered with an error (HTTP {status}). The problem is on Litterbox's side, not Snag's or the clip's. Try again later, or upload to Streamable."
        )),
        _ => Some(format!("Litterbox refused the upload (HTTP {status}): {}", http::snippet(text))),
    }
}

#[cfg(test)]
mod tests {
    use super::refusal;

    #[test]
    fn says_why_litterbox_said_no() {
        assert_eq!(refusal(200, "https://litter.catbox.moe/abc123.mp4"), None);
        // Its server failing: said plainly, without the error page.
        let down = refusal(500, "<!doctype html><title>500 | Internal Server Error</title>").unwrap();
        assert!(down.contains("isn't working right now") && down.contains("HTTP 500") && !down.contains("doctype"), "{down}");
        assert!(refusal(503, "").unwrap().contains("isn't working"));
        // Anything else: what it said.
        assert_eq!(refusal(412, "No files given.").unwrap(), "Litterbox refused the upload (HTTP 412): No files given.");
        assert!(refusal(200, "Something went wrong").unwrap().contains("HTTP 200"));
    }
}
