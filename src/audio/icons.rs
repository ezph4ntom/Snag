//! App icons for the editor's sound options.
//!
//! When the recorder first hears an app, it saves that app's icon as a small
//! PNG in Snag's local folder (`icons\<hash of the app's name>.png`). Clips
//! only carry the app's name (never where it's installed), so the editor
//! finds the icon by that name; on another PC it draws the name's first
//! letter instead.

use std::path::{Path, PathBuf};

use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDIBits, HBITMAP,
};
use windows::Win32::UI::Shell::SHDefExtractIconW;
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};
use windows::core::PCWSTR;

/// Icons are saved this many pixels square.
pub const SIZE: u32 = 48;

/// Where the icon of the app called `name` is kept.
pub fn path_for(name: &str) -> PathBuf {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.trim().to_lowercase().bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    crate::paths::local_dir().join("icons").join(format!("{h:016x}.png"))
}

/// Saves `exe`'s icon for the app called `name` (quietly does nothing when
/// it has none).
pub fn save(exe: &Path, name: &str) {
    let Some(rgba) = icon_rgba(exe, SIZE) else { return };
    let path = path_for(name);
    let part = path.with_extension("png.part");
    let written = (|| -> anyhow::Result<()> {
        std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
        let file = std::io::BufWriter::new(std::fs::File::create(&part)?);
        let mut enc = png::Encoder::new(file, SIZE, SIZE);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(&rgba)?;
        Ok(())
    })();
    match written {
        Ok(()) => {
            let _ = std::fs::rename(&part, &path);
        }
        Err(e) => {
            log::info!("couldn't save the icon of {name}: {e:#}");
            let _ = std::fs::remove_file(&part);
        }
    }
}

/// The first icon in `exe`, `size` pixels square, as RGBA.
pub fn icon_rgba(exe: &Path, size: u32) -> Option<Vec<u8>> {
    let wide: Vec<u16> = exe.as_os_str().encode_wide_z();
    let mut icon = HICON::default();
    // SAFETY: valid NUL-terminated path; we own and destroy the icon.
    unsafe {
        SHDefExtractIconW(PCWSTR(wide.as_ptr()), 0, 0, Some(&mut icon), None, size).ok().ok()?;
        if icon.is_invalid() {
            return None;
        }
        let pixels = icon_pixels(icon, size);
        let _ = DestroyIcon(icon);
        pixels
    }
}

/// SAFETY: `icon` must be a valid icon handle.
unsafe fn icon_pixels(icon: HICON, size: u32) -> Option<Vec<u8>> {
    let mut info = ICONINFO::default();
    unsafe { GetIconInfo(icon, &mut info).ok()? };
    let read = |bitmap: HBITMAP| -> Option<Vec<u8>> {
        if bitmap.is_invalid() {
            return None;
        }
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size as i32,
                biHeight: -(size as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut px = vec![0u8; (size * size * 4) as usize];
        // SAFETY: a memory DC for GetDIBits; the buffer holds size x size
        // 32-bit pixels, as the header asks for.
        unsafe {
            let dc = CreateCompatibleDC(None);
            let lines = GetDIBits(dc, bitmap, 0, size, Some(px.as_mut_ptr().cast()), &mut bmi, DIB_RGB_COLORS);
            let _ = DeleteDC(dc);
            (lines == size as i32).then_some(px)
        }
    };
    let color = read(info.hbmColor);
    let mask = read(info.hbmMask);
    // SAFETY: GetIconInfo made copies of the bitmaps for us to delete.
    unsafe {
        let _ = DeleteObject(info.hbmColor.into());
        let _ = DeleteObject(info.hbmMask.into());
    }
    let mut px = color?;
    // BGRA -> RGBA. Old icons have no alpha: their mask says what shows.
    let has_alpha = px.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
    for (i, p) in px.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        p.swap(0, 2);
        if !has_alpha {
            let hidden = mask.as_ref().is_some_and(|m| m[i * 4] != 0);
            p[3] = if hidden { 0 } else { 255 };
        }
    }
    Some(px)
}

trait WideZ {
    fn encode_wide_z(&self) -> Vec<u16>;
}

impl WideZ for std::ffi::OsStr {
    fn encode_wide_z(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().chain([0]).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exe_icon_reads_as_rgba() {
        let notepad = PathBuf::from(std::env::var("WINDIR").unwrap_or("C:\\Windows".into())).join("notepad.exe");
        let px = icon_rgba(&notepad, SIZE).expect("notepad has an icon");
        assert_eq!(px.len(), (SIZE * SIZE * 4) as usize);
        assert!(px.as_chunks::<4>().0.iter().any(|p| p[3] == 255), "something opaque");
        assert!(px.as_chunks::<4>().0.iter().any(|p| p[3] == 0), "a transparent corner");
        // Names map to one file each, whatever the case.
        assert_eq!(path_for("Spotify"), path_for(" spotify "));
        assert_ne!(path_for("Spotify"), path_for("Discord"));
    }
}
