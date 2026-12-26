//! What the clip library remembers besides the files themselves:
//! favourites, imported folders ("collections"), uploaded links and the
//! Streamable plan. `%APPDATA%\Snag\library.json`, written only by the
//! window process.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::upload::streamable::Plan;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Host {
    Streamable,
    Litterbox,
}

impl Host {
    pub fn name(self) -> &'static str {
        match self {
            Host::Streamable => "Streamable",
            Host::Litterbox => "Litterbox",
        }
    }
}

/// A clip that was uploaded, and where.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct UploadRecord {
    pub path: PathBuf,
    pub title: String,
    pub host: Host,
    pub url: String,
    /// Unix seconds.
    pub uploaded_at: u64,
    /// Unix seconds; None = kept until deleted.
    pub expires_at: Option<u64>,
    pub bytes: u64,
}

impl UploadRecord {
    pub fn expired(&self) -> bool {
        self.expires_at.is_some_and(|e| e <= now())
    }

    /// "Expires in 3 days" / "Expired" / "Kept until you delete it".
    pub fn expiry_text(&self) -> String {
        let Some(at) = self.expires_at else { return "Never expires".into() };
        let left = at.saturating_sub(now());
        match left {
            0 => "Expired".into(),
            1..=3599 => format!("Expires in {} min", left.div_ceil(60)),
            3600..=259_199 => format!("Expires in {} h", left / 3600),
            _ => format!("Expires in {} days", left / 86_400),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Library {
    pub favorites: BTreeSet<PathBuf>,
    /// Extra folders shown in the library, each as its own filter.
    pub collections: Vec<PathBuf>,
    /// Newest last.
    pub uploads: Vec<UploadRecord>,
    /// The "Log in with Streamable / Skip" card was answered.
    pub onboarding_done: bool,
    /// The connected Streamable account's plan (None = not connected).
    pub streamable: Option<Plan>,
    /// How the Clips tab lays clips out.
    pub view: ClipView,
    /// Clip cards show the app each clip came from (its game tag) instead
    /// of the file name. Clicking a card's name still shows the other one.
    pub app_names: bool,
}

/// The Clips tab's layouts.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum ClipView {
    /// Cards with a big thumbnail, upload and trim buttons.
    #[default]
    Grid,
    /// Smaller cards: thumbnail, title and length.
    Compact,
    /// One row per clip.
    List,
}

/// The video types the Clips tab lists.
const VIDEO_TYPES: [&str; 4] = ["mp4", "mkv", "mov", "m4v"];

/// A video the Clips tab lists (by its extension).
pub fn is_video(path: &Path) -> bool {
    path.extension().is_some_and(|x| VIDEO_TYPES.iter().any(|v| x.eq_ignore_ascii_case(v)))
}

/// Checks that `path` is something the Clips tab may move to the Recycle
/// Bin: an existing video (any type the tab lists, made by Snag or not) or
/// .png file directly inside one of the library's `folders` (the clips
/// folder and the folders added to the library), after resolving `..` and
/// links. Returns the resolved path.
pub fn deletable(path: &Path, folders: &[&Path]) -> Result<PathBuf, String> {
    if !is_video(path) && !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("png")) {
        return Err("only videos and .png files can be deleted here".into());
    }
    let file = std::fs::canonicalize(path).map_err(|_| "the file is gone".to_string())?;
    let inside = file.is_file()
        && folders.iter().filter_map(|d| std::fs::canonicalize(d).ok()).any(|d| file.parent() == Some(d.as_path()));
    if !inside {
        return Err("only clips in the clips folder or a folder added to the library can be deleted here".into());
    }
    Ok(plain_path(file))
}

/// `\\?\C:\x` -> `C:\x` and `\\?\UNC\server\share` -> `\\server\share`:
/// canonicalize's long-path form, which the Recycle Bin call refuses.
pub(crate) fn plain_path(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p
    }
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Library {
    pub fn file() -> PathBuf {
        crate::paths::config_dir().join("library.json")
    }

    pub fn load() -> Library {
        let mut lib: Library =
            std::fs::read_to_string(Self::file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        lib.streamable = lib.streamable.map(Plan::repaired);
        lib
    }

    /// Writes atomically (temp file + rename).
    pub fn save(&self) {
        let path = Self::file();
        let tmp = path.with_extension("json.tmp");
        let result = std::fs::create_dir_all(crate::paths::config_dir())
            .and_then(|()| std::fs::write(&tmp, serde_json::to_vec_pretty(self).unwrap_or_default()))
            .and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(e) = result {
            log::warn!("couldn't save the library: {e}");
        }
    }

    /// The live (unexpired) upload of this file, newest first. `size`: the
    /// file's size now; a link made when it had another size shows the clip
    /// as it was before it was overwritten, so it isn't this file's.
    pub fn upload_of(&self, path: &Path, size: u64) -> Option<&UploadRecord> {
        self.uploads.iter().rev().find(|u| u.path == path && !u.expired() && u.bytes == size)
    }
}

#[cfg(test)]
mod tests {
    use super::{Host, Library, UploadRecord, deletable, now};
    use std::path::{Path, PathBuf};

    #[test]
    fn a_link_from_before_an_overwrite_is_not_the_clips_link() {
        let record = |url: &str, bytes: u64, expires_at: Option<u64>| UploadRecord {
            path: PathBuf::from("a.mp4"),
            title: "a".into(),
            host: Host::Streamable,
            url: url.into(),
            uploaded_at: now(),
            expires_at,
            bytes,
        };
        let mut lib = Library { uploads: vec![record("whole", 900, None)], ..Default::default() };
        let link = |lib: &Library, size: u64| lib.upload_of(Path::new("a.mp4"), size).map(|u| u.url.clone());
        assert_eq!(link(&lib, 900).as_deref(), Some("whole"));
        assert_eq!(lib.upload_of(Path::new("b.mp4"), 900), None);
        // Trimmed over the original: the old link no longer counts, a new
        // upload does (also when the old one finished after it).
        assert_eq!(link(&lib, 300), None);
        lib.uploads.push(record("trimmed", 300, None));
        lib.uploads.push(record("late", 900, None));
        assert_eq!(link(&lib, 300).as_deref(), Some("trimmed"));
        // The original back from the Recycle Bin: its own link again.
        assert_eq!(link(&lib, 900).as_deref(), Some("late"));
        lib.uploads.push(record("gone", 300, Some(1)));
        assert_eq!(link(&lib, 300).as_deref(), Some("trimmed"));
    }

    #[test]
    fn only_clips_in_the_library_folders_can_be_deleted() {
        let root = std::env::temp_dir().join(format!("snag-delete-guard-{}", std::process::id()));
        let clips = root.join("clips");
        let added = root.join("added");
        let other = root.join("other");
        for d in [&clips, &added, &other, &clips.join("sub")] {
            std::fs::create_dir_all(d).unwrap();
        }
        for f in [
            clips.join("a.mp4"),
            clips.join("b.PNG"),
            clips.join("c.txt"),
            clips.join("Medal clip.mkv"),
            clips.join("sub").join("f.mp4"),
            added.join("g.MOV"),
            other.join("d.mp4"),
        ] {
            std::fs::write(f, b"x").unwrap();
        }
        std::fs::create_dir_all(clips.join("folder.mp4")).unwrap();
        let folders = [clips.as_path(), added.as_path()];

        let ok = deletable(&clips.join("a.mp4"), &folders).unwrap();
        assert!(!ok.to_string_lossy().starts_with(r"\\?\"), "plain path for the Recycle Bin: {}", ok.display());
        assert!(ok.ends_with("a.mp4") && ok.is_file());
        assert_eq!(super::plain_path(r"\\?\UNC\nas\share\c.mp4".into()), std::path::PathBuf::from(r"\\nas\share\c.mp4"));
        assert!(deletable(&clips.join("b.PNG"), &folders).is_ok());
        // Videos Snag didn't make, in the clips folder or an added folder.
        assert!(deletable(&clips.join("Medal clip.mkv"), &folders).is_ok());
        assert!(deletable(&added.join("g.MOV"), &folders).is_ok());
        // Wrong type, outside the folders (also via ".."), in a subfolder
        // (not listed), missing, a folder.
        assert!(deletable(&clips.join("c.txt"), &folders).is_err());
        assert!(deletable(&other.join("d.mp4"), &folders).is_err());
        assert!(deletable(&clips.join("..").join("other").join("d.mp4"), &folders).is_err());
        assert!(deletable(&clips.join("sub").join("f.mp4"), &folders).is_err());
        assert!(deletable(&clips.join("gone.mp4"), &folders).is_err());
        assert!(deletable(&clips.join("folder.mp4"), &folders).is_err());
        assert!(deletable(&added.join("g.MOV"), &[clips.as_path()]).is_err(), "a folder no longer in the library");
        // A clips folder named like the start of another folder.
        let clips2 = root.join("clips2");
        std::fs::create_dir_all(&clips2).unwrap();
        std::fs::write(clips2.join("e.mp4"), b"x").unwrap();
        assert!(deletable(&clips2.join("e.mp4"), &folders).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }
}
