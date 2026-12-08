//! Standalone interactive Win32 preview window for `menyoo-dx12`.
//!
//! Run `cargo run --release` (or `menyoo-preview.exe`) to test every submenu,
//! theme, floating 320x180 Studio Preview PNG card, hotkey, and procedural UI
//! sound cue directly on desktop without attaching to a host game.
//!
//! `EZS_SHOT=<dir>` writes a BMP of the EzsMenu window for every tab and exits.

fn main() {
    if let Ok(dir) = std::env::var("EZS_SHOT") {
        for tab in 0..4 {
            if let Some(frame) = menyoo_dx12::ezs_preview_frame(tab) {
                let path = std::path::Path::new(&dir).join(format!("ezs_tab{tab}.bmp"));
                if let Err(e) = write_bmp(&path, &frame, 1920, 1080) {
                    eprintln!("{}: {e}", path.display());
                }
            }
        }
        return;
    }
    menyoo_dx12::run_preview_window();
}

fn write_bmp(path: &std::path::Path, px: &[u32], w: u32, h: u32) -> std::io::Result<()> {
    let data_len = w * h * 4;
    let mut out = Vec::with_capacity(54 + data_len as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(54 + data_len).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(-(h as i32)).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0u8; 24]);
    for p in px {
        out.extend_from_slice(&p.to_le_bytes());
    }
    std::fs::write(path, out)
}
