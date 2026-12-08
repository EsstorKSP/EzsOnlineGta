//! Pixel-faithful Menyoo DX12 — Native DirectX 12 Overlay for GTA 1080p premultiplied-BGRA UI renderer.
//!
//! Geometry, proportions, gradients, rank-globe toggle indicators, footer chevrons,
//! color swatch previews, feed notifications, and instructional buttons follow
//! MAFINS's original `Menu.cpp` (GPL-3.0), enhanced with crisp anti-aliased GDI
//! typography, smooth Pricedown-style outlining, animated `MP_MENU_GLARE` sheen,
//! and "NATIVE DIRECTX 12 FOR GTA" visual styling.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{COLORREF, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, AddFontResourceExW, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DIB_RGB_COLORS, DT_LEFT, DT_NOCLIP,
    DT_NOPREFIX, DT_SINGLELINE, DeleteDC, DeleteObject, DrawTextW, FONT_CHARSET,
    FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FONT_QUALITY, FR_PRIVATE, FW_HEAVY, FW_NORMAL,
    FW_SEMIBOLD, GetTextExtentPoint32W, GetTextFaceW, HBITMAP, HDC, HFONT, HGDIOBJ, SelectObject,
    SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::core::PCWSTR;

use super::config::{MenuFont, Rgba};
use super::menu::{
    Action, ItemRight, MENU_BETOP, MENU_MAXOP, MENU_SCROLLOP, MenuItem, MenyooState, SubmenuId,
    TextPromptKind,
};
use super::postfx::{PostFxParams, apply_cpu_postfx};
use super::previews::{PREVIEW_H, PREVIEW_W, PreviewCache, PreviewSpec};

pub const CANVAS_W: usize = 1920;
pub const CANVAS_H: usize = 1080;

const TEXT_SCRATCH_W: usize = 720;
const TEXT_SCRATCH_H: usize = 128;

/// Premultiplied BGRA pixel packed as `0xAA_RR_GG_BB` (little-endian `[B, G, R, A]`).
#[inline(always)]
fn pack_premul(r: u8, g: u8, b: u8, a: u8) -> u32 {
    let af = u32::from(a);
    let pr = (u32::from(r) * af + 127) / 255;
    let pg = (u32::from(g) * af + 127) / 255;
    let pb = (u32::from(b) * af + 127) / 255;
    (af << 24) | (pr << 16) | (pg << 8) | pb
}

#[inline(always)]
fn blend_premul(dst: u32, r: u8, g: u8, b: u8, a: u8) -> u32 {
    if a == 0 {
        return dst;
    }
    if a == 255 || dst == 0 {
        return pack_premul(r, g, b, a);
    }
    let sa = u32::from(a);
    let inv = 255 - sa;
    let sr = (u32::from(r) * sa + 127) / 255;
    let sg = (u32::from(g) * sa + 127) / 255;
    let sb = (u32::from(b) * sa + 127) / 255;

    let da = (dst >> 24) & 0xFF;
    let dr = (dst >> 16) & 0xFF;
    let dg = (dst >> 8) & 0xFF;
    let db = dst & 0xFF;

    let oa = (sa + (da * inv + 127) / 255).min(255);
    let or = (sr + (dr * inv + 127) / 255).min(255);
    let og = (sg + (dg * inv + 127) / 255).min(255);
    let ob = (sb + (db * inv + 127) / 255).min(255);
    (oa << 24) | (or << 16) | (og << 8) | ob
}

/// One candidate face for a GTA font slot.
struct FaceChoice {
    face: &'static str,
    weight: i32,
    italic: u32,
    /// Size multiplier that makes this face match the stand-in face's visual size.
    scale: f32,
}

/// Candidate faces per GTA font slot, real Menyoo faces first. The last entry is a stock
/// Windows 10/11 face and is always used when nothing earlier is installed.
fn face_chain(style: MenuFont, bold: bool) -> Vec<FaceChoice> {
    let normal = FW_NORMAL.0 as i32;
    let semibold = FW_SEMIBOLD.0 as i32;
    let body = if bold { semibold } else { normal };
    let fc = |face, weight, italic, scale| FaceChoice { face, weight, italic, scale };
    match style {
        // GTA font 7: Pricedown (Menyoo titles). Pricedown's caps are shorter than Impact's.
        MenuFont::Pricedown => vec![
            fc("Pricedown Bl", normal, 0, 1.16),
            fc("Pricedown", normal, 0, 1.16),
            fc("Impact", FW_HEAVY.0 as i32, 0, 1.0),
        ],
        // GTA font 4: Chalet Comprime Cologne (Menyoo option rows).
        MenuFont::Impact => vec![
            fc("Chalet Comprime Cologne", body, 0, 1.0),
            fc("Chalet Comprime", body, 0, 1.0),
            fc("ChaletComprime-CologneSixty", body, 0, 1.0),
            fc("Bahnschrift SemiCondensed", body, 0, 1.0),
        ],
        // GTA font 1: HouseScript (Menyoo section breaks).
        MenuFont::Italic => vec![
            fc("HouseScript", normal, 0, 1.0),
            fc("House Script", normal, 0, 1.0),
            fc("Segoe Script", normal, 1, 1.0),
        ],
        MenuFont::Caps => vec![fc("Bahnschrift SemiCondensed", semibold, 0, 1.0)],
        // GTA font 0: Chalet London (values, option count, instructional buttons).
        MenuFont::Arial => vec![
            fc("Chalet London", body, 0, 1.0),
            fc("Chalet-LondonNineteenSixty", body, 0, 1.0),
            fc("Segoe UI", body, 0, 1.0),
        ],
    }
}

fn create_gdi_font(face: &str, px_h: i32, weight: i32, italic: u32) -> HFONT {
    let wide: Vec<u16> = face.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: creating a Win32 logical font from a NUL-terminated UTF-16 face name.
    unsafe {
        CreateFontW(
            -px_h,
            0,
            0,
            0,
            weight,
            italic,
            0,
            0,
            FONT_CHARSET(0),
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            FONT_QUALITY(ANTIALIASED_QUALITY.0),
            0,
            PCWSTR(wide.as_ptr()),
        )
    }
}

/// Registers every `.ttf` / `.otf` in `menyooStuff/Fonts/` as a process-private GDI font,
/// so dropping in Pricedown (or other GTA font files you own) gives the exact Menyoo look.
/// Runs once per process; returns how many font files were registered.
pub fn register_private_fonts(stuff_dir: &std::path::Path) -> usize {
    static REGISTERED: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *REGISTERED.get_or_init(|| {
        let Ok(entries) = std::fs::read_dir(stuff_dir.join("Fonts")) else {
            return 0;
        };
        let mut count = 0;
        for path in entries.flatten().map(|e| e.path()) {
            let is_font = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("ttf") || e.eq_ignore_ascii_case("otf"));
            if !is_font {
                continue;
            }
            let wide: Vec<u16> = path
                .as_os_str()
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            // SAFETY: registering a font file privately for this process only.
            if unsafe { AddFontResourceExW(PCWSTR(wide.as_ptr()), FR_PRIVATE, None) } > 0 {
                count += 1;
            }
        }
        count
    })
}

const MAX_MEASURE_CACHE: usize = 1024;
const MAX_GLYPH_CACHE: usize = 256;
const MAX_FONT_CACHE: usize = 64;

#[inline]
fn fnv1a_text_key(style: u8, px_h: i32, bold: bool, outline_rad: i32, text: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mix = |h: &mut u64, b: u8| {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    mix(&mut h, style);
    for b in px_h.to_le_bytes() {
        mix(&mut h, b);
    }
    mix(&mut h, u8::from(bold));
    for b in outline_rad.to_le_bytes() {
        mix(&mut h, b);
    }
    for &b in text.as_bytes() {
        mix(&mut h, b);
    }
    h
}

struct CachedMeasure {
    text: String,
    style: u8,
    px_h: i32,
    bold: bool,
    w: i32,
    h: i32,
    last_use: u64,
}

struct CachedGlyphRun {
    text: String,
    style: u8,
    px_h: i32,
    bold: bool,
    outline_rad: i32,
    bw: usize,
    bh: usize,
    pad: i32,
    advance_x: i32,
    mask: Vec<u8>,
    outline: Vec<u8>,
    last_use: u64,
}

/// Reusable Win32 GDI anti-aliased text rasterizer into a black scratch DIB,
/// backed by bounded LRU caches so unchanged menu strings require zero GDI syscalls.
struct TextRasterizer {
    hdc: HDC,
    hbmp: HBITMAP,
    old_bmp: HGDIOBJ,
    bits: *mut u32,
    fonts: HashMap<(u8, i32, bool), HFONT>,
    mask: Vec<u8>,
    outline: Vec<u8>,
    measure_cache: HashMap<u64, CachedMeasure>,
    glyph_cache: HashMap<u64, CachedGlyphRun>,
    use_seq: u64,
    #[cfg(test)]
    glyph_cache_hits: u64,
    #[cfg(test)]
    glyph_cache_misses: u64,
    #[cfg(test)]
    measure_cache_hits: u64,
    #[cfg(test)]
    measure_cache_misses: u64,
    #[cfg(test)]
    gdi_live_handles: std::sync::Arc<std::sync::atomic::AtomicIsize>,
}

// SAFETY: accessed only under the renderer's single mutex.
unsafe impl Send for TextRasterizer {}

impl Drop for TextRasterizer {
    fn drop(&mut self) {
        // SAFETY: freeing GDI resources owned by this struct (always unselect before DeleteObject).
        unsafe {
            for (_, f) in self.fonts.drain() {
                if !f.is_invalid() {
                    let _ = DeleteObject(f.into());
                    #[cfg(test)]
                    self.gdi_live_handles
                        .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            if !self.hdc.is_invalid() {
                if !self.old_bmp.is_invalid() {
                    SelectObject(self.hdc, self.old_bmp);
                }
                if !self.hbmp.is_invalid() {
                    let _ = DeleteObject(self.hbmp.into());
                    #[cfg(test)]
                    self.gdi_live_handles
                        .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                }
                let _ = DeleteDC(self.hdc);
                #[cfg(test)]
                self.gdi_live_handles
                    .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            } else if !self.hbmp.is_invalid() {
                let _ = DeleteObject(self.hbmp.into());
                #[cfg(test)]
                self.gdi_live_handles
                    .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
}

impl TextRasterizer {
    fn new() -> Self {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: TEXT_SCRATCH_W as i32,
                biHeight: -(TEXT_SCRATCH_H as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: creating a private offscreen memory DC + 32-bit DIB section.
        let (hdc, hbmp, old_bmp) = unsafe {
            let hdc = CreateCompatibleDC(None);
            let hbmp = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .unwrap_or_default();
            let old_bmp = if !hdc.is_invalid() && !hbmp.is_invalid() {
                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, COLORREF(0x00FF_FFFF));
                SelectObject(hdc, hbmp.into())
            } else {
                HGDIOBJ::default()
            };
            (hdc, hbmp, old_bmp)
        };
        #[cfg(test)]
        let initial_handles = isize::from(!hdc.is_invalid()) + isize::from(!hbmp.is_invalid());
        Self {
            hdc,
            hbmp,
            old_bmp,
            bits: bits.cast::<u32>(),
            fonts: HashMap::new(),
            mask: vec![0u8; TEXT_SCRATCH_W * TEXT_SCRATCH_H],
            outline: vec![0u8; TEXT_SCRATCH_W * TEXT_SCRATCH_H],
            measure_cache: HashMap::with_capacity(256),
            glyph_cache: HashMap::with_capacity(128),
            use_seq: 0,
            #[cfg(test)]
            glyph_cache_hits: 0,
            #[cfg(test)]
            glyph_cache_misses: 0,
            #[cfg(test)]
            measure_cache_hits: 0,
            #[cfg(test)]
            measure_cache_misses: 0,
            #[cfg(test)]
            gdi_live_handles: std::sync::Arc::new(std::sync::atomic::AtomicIsize::new(
                initial_handles,
            )),
        }
    }

    fn clear_cache(&mut self) {
        self.measure_cache.clear();
        self.glyph_cache.clear();
    }

    fn evict_measure_cache_if_full(&mut self) {
        if self.measure_cache.len() < MAX_MEASURE_CACHE {
            return;
        }
        let mut ages: Vec<(u64, u64)> = self
            .measure_cache
            .iter()
            .map(|(&k, v)| (v.last_use, k))
            .collect();
        ages.sort_unstable_by_key(|&(age, _)| age);
        let drop_n = (MAX_MEASURE_CACHE / 4).min(ages.len());
        for &(_, k) in &ages[..drop_n] {
            self.measure_cache.remove(&k);
        }
    }

    fn evict_glyph_cache_if_full(&mut self) {
        if self.glyph_cache.len() < MAX_GLYPH_CACHE {
            return;
        }
        let mut ages: Vec<(u64, u64)> = self
            .glyph_cache
            .iter()
            .map(|(&k, v)| (v.last_use, k))
            .collect();
        ages.sort_unstable_by_key(|&(age, _)| age);
        let drop_n = (MAX_GLYPH_CACHE / 4).min(ages.len());
        for &(_, k) in &ages[..drop_n] {
            self.glyph_cache.remove(&k);
        }
    }

    /// Resolves a GTA font slot to a GDI font: the real Menyoo/GTA face when it is installed
    /// (system-wide or dropped into `menyooStuff/Fonts/`), else the closest stock Windows face.
    /// `px_h` is in stand-in units; a real face applies its own `scale` so sizes stay matched.
    fn font(&mut self, style: MenuFont, px_h: i32, bold: bool) -> HFONT {
        let key = (style as u8, px_h, bold);
        if let Some(&f) = self.fonts.get(&key) {
            return f;
        }
        // Keep GDI HFONT handles strictly bounded across arbitrary font/scale/theme sweeps.
        if self.fonts.len() >= MAX_FONT_CACHE {
            for (_, old_f) in self.fonts.drain() {
                if !old_f.is_invalid() {
                    // SAFETY: no font in `self.fonts` remains selected in `self.hdc` between calls.
                    unsafe {
                        let _ = DeleteObject(old_f.into());
                    }
                    #[cfg(test)]
                    self.gdi_live_handles
                        .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        let chain = face_chain(style, bold);
        let mut chosen = HFONT::default();
        for (i, choice) in chain.iter().enumerate() {
            let px = ((px_h as f32) * choice.scale).round().max(1.0) as i32;
            let hfont = create_gdi_font(choice.face, px, choice.weight, choice.italic);
            #[cfg(test)]
            if !hfont.is_invalid() {
                self.gdi_live_handles
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if i + 1 == chain.len() || self.face_matches(hfont, choice.face) {
                chosen = hfont;
                break;
            }
            if !hfont.is_invalid() {
                // SAFETY: discarding a font we just created and never selected for drawing.
                unsafe {
                    let _ = DeleteObject(hfont.into());
                }
                #[cfg(test)]
                self.gdi_live_handles
                    .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if !chosen.is_invalid() {
            self.fonts.insert(key, chosen);
        }
        chosen
    }

    /// True when GDI actually realised `want` (not a silent substitute face).
    fn face_matches(&self, f: HFONT, want: &str) -> bool {
        if self.hdc.is_invalid() || f.is_invalid() {
            return false;
        }
        let mut buf = [0u16; 64];
        // SAFETY: temporarily selecting a font into our private DC to read its realised face.
        let n = unsafe {
            let old = SelectObject(self.hdc, f.into());
            let n = GetTextFaceW(self.hdc, Some(&mut buf));
            SelectObject(self.hdc, old);
            n
        };
        if n <= 0 {
            return false;
        }
        let got = String::from_utf16_lossy(&buf[..(n as usize).min(buf.len())]);
        got.trim_end_matches('\0').eq_ignore_ascii_case(want)
    }

    fn measure(&mut self, text: &str, style: MenuFont, px_h: i32, bold: bool) -> (i32, i32) {
        self.measure_inner(text, style, px_h, bold, true)
    }

    fn measure_volatile(
        &mut self,
        text: &str,
        style: MenuFont,
        px_h: i32,
        bold: bool,
    ) -> (i32, i32) {
        self.measure_inner(text, style, px_h, bold, false)
    }

    fn measure_inner(
        &mut self,
        text: &str,
        style: MenuFont,
        px_h: i32,
        bold: bool,
        cache_result: bool,
    ) -> (i32, i32) {
        if self.hdc.is_invalid() || text.is_empty() {
            return (0, px_h);
        }
        let style_id = style as u8;
        let key = fnv1a_text_key(style_id, px_h, bold, 0, text);
        self.use_seq = self.use_seq.wrapping_add(1);
        let seq = self.use_seq;
        if let Some(hit) = self.measure_cache.get_mut(&key)
            && hit.style == style_id
            && hit.px_h == px_h
            && hit.bold == bold
            && hit.text == text
        {
            hit.last_use = seq;
            #[cfg(test)]
            {
                self.measure_cache_hits += 1;
            }
            return (hit.w, hit.h);
        }

        #[cfg(test)]
        {
            self.measure_cache_misses += 1;
        }
        let f = self.font(style, px_h, bold);
        let mut stack_buf = [0u16; 128];
        let heap_buf: Vec<u16>;
        let wide: &[u16] = if matches!(style, MenuFont::Caps) {
            if text.is_ascii() && text.len() <= stack_buf.len() {
                for (i, b) in text.bytes().enumerate() {
                    stack_buf[i] = u16::from(b.to_ascii_uppercase());
                }
                &stack_buf[..text.len()]
            } else {
                heap_buf = text.to_uppercase().encode_utf16().collect();
                &heap_buf
            }
        } else if text.is_ascii() && text.len() <= stack_buf.len() {
            for (i, b) in text.bytes().enumerate() {
                stack_buf[i] = u16::from(b);
            }
            &stack_buf[..text.len()]
        } else {
            let mut n = 0usize;
            let mut overflow = false;
            for ch in text.chars() {
                let len = ch.len_utf16();
                if n + len > stack_buf.len() {
                    overflow = true;
                    break;
                }
                ch.encode_utf16(&mut stack_buf[n..n + len]);
                n += len;
            }
            if overflow {
                heap_buf = text.encode_utf16().collect();
                &heap_buf
            } else {
                &stack_buf[..n]
            }
        };
        let mut sz = SIZE::default();
        // SAFETY: measuring text into stack `SIZE` using our private memory DC.
        unsafe {
            let old = SelectObject(self.hdc, f.into());
            let _ = GetTextExtentPoint32W(self.hdc, wide, &mut sz);
            SelectObject(self.hdc, old);
        }
        let w = sz.cx;
        let h = sz.cy.max(px_h);
        if cache_result && text.len() <= 160 {
            self.evict_measure_cache_if_full();
            self.measure_cache.insert(
                key,
                CachedMeasure {
                    text: text.to_owned(),
                    style: style_id,
                    px_h,
                    bold,
                    w,
                    h,
                    last_use: seq,
                },
            );
        }
        (w, h)
    }

    #[allow(clippy::too_many_arguments)]
    fn composite_cached_run(
        canvas: &mut Canvas,
        run: &CachedGlyphRun,
        x: i32,
        y: i32,
        color: Rgba,
        outline_col: Option<Rgba>,
    ) {
        let ox = x - run.pad;
        let oy = y - run.pad;
        let bw = run.bw;
        let bh = run.bh;
        canvas.mark_dirty(ox, oy, ox + bw as i32, oy + bh as i32);

        if let Some(oc) = outline_col
            && !run.outline.is_empty()
        {
            let oca = u32::from(oc.a);
            for row in 0..bh {
                let py = oy + row as i32;
                if py < 0 || py >= CANVAS_H as i32 {
                    continue;
                }
                let row_off = row * bw;
                let dst_row = py as usize * CANVAS_W;
                for col in 0..bw {
                    let m = run.outline[row_off + col];
                    if m == 0 {
                        continue;
                    }
                    let px = ox + col as i32;
                    if px < 0 || px >= CANVAS_W as i32 {
                        continue;
                    }
                    let a = ((oca * u32::from(m) + 127) / 255) as u8;
                    let idx = dst_row + px as usize;
                    canvas.pixels[idx] = blend_premul(canvas.pixels[idx], oc.r, oc.g, oc.b, a);
                }
            }
        }

        let ca = u32::from(color.a);
        for row in 0..bh {
            let py = oy + row as i32;
            if py < 0 || py >= CANVAS_H as i32 {
                continue;
            }
            let row_off = row * bw;
            let dst_row = py as usize * CANVAS_W;
            for col in 0..bw {
                let m = run.mask[row_off + col];
                if m == 0 {
                    continue;
                }
                let px = ox + col as i32;
                if px < 0 || px >= CANVAS_W as i32 {
                    continue;
                }
                let a = ((ca * u32::from(m) + 127) / 255) as u8;
                let idx = dst_row + px as usize;
                canvas.pixels[idx] = blend_premul(canvas.pixels[idx], color.r, color.g, color.b, a);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        canvas: &mut Canvas,
        text: &str,
        x: i32,
        y: i32,
        style: MenuFont,
        px_h: i32,
        bold: bool,
        color: Rgba,
        outline: Option<(Rgba, i32)>,
    ) -> i32 {
        self.draw_inner(canvas, text, x, y, style, px_h, bold, color, outline, true)
    }

    /// Rasterizes rapidly changing 60 Hz HUD readouts (FPS, XYZ, live clock, speed) without
    /// inserting into `glyph_cache` or `measure_cache` so stable menu rows are never evicted.
    #[allow(clippy::too_many_arguments)]
    fn draw_volatile(
        &mut self,
        canvas: &mut Canvas,
        text: &str,
        x: i32,
        y: i32,
        style: MenuFont,
        px_h: i32,
        bold: bool,
        color: Rgba,
        outline: Option<(Rgba, i32)>,
    ) -> i32 {
        self.draw_inner(canvas, text, x, y, style, px_h, bold, color, outline, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_inner(
        &mut self,
        canvas: &mut Canvas,
        text: &str,
        x: i32,
        y: i32,
        style: MenuFont,
        px_h: i32,
        bold: bool,
        color: Rgba,
        outline: Option<(Rgba, i32)>,
        cache_glyph: bool,
    ) -> i32 {
        if self.hdc.is_invalid() || self.bits.is_null() || text.is_empty() || color.a == 0 {
            return 0;
        }
        let style_id = style as u8;
        let outline_rad = outline.map_or(0, |(_, r)| r.max(0));
        let outline_col = outline.map(|(oc, _)| oc);
        let key = fnv1a_text_key(style_id, px_h, bold, outline_rad, text);
        self.use_seq = self.use_seq.wrapping_add(1);
        let seq = self.use_seq;

        if cache_glyph
            && let Some(hit) = self.glyph_cache.get_mut(&key)
            && hit.style == style_id
            && hit.px_h == px_h
            && hit.bold == bold
            && hit.outline_rad == outline_rad
            && hit.text == text
        {
            hit.last_use = seq;
            #[cfg(test)]
            {
                self.glyph_cache_hits += 1;
            }
            let adv = hit.advance_x;
            Self::composite_cached_run(canvas, hit, x, y, color, outline_col);
            return adv;
        }

        #[cfg(test)]
        if cache_glyph {
            self.glyph_cache_misses += 1;
        }
        let pad = outline_rad + 2;
        let f = self.font(style, px_h, bold);
        let mut stack_buf = [0u16; 128];
        let mut heap_buf: Vec<u16>;
        let wide: &mut [u16] = if matches!(style, MenuFont::Caps) {
            if text.is_ascii() && text.len() <= stack_buf.len() {
                for (i, b) in text.bytes().enumerate() {
                    stack_buf[i] = u16::from(b.to_ascii_uppercase());
                }
                &mut stack_buf[..text.len()]
            } else {
                heap_buf = text.to_uppercase().encode_utf16().collect();
                &mut heap_buf
            }
        } else if text.is_ascii() && text.len() <= stack_buf.len() {
            for (i, b) in text.bytes().enumerate() {
                stack_buf[i] = u16::from(b);
            }
            &mut stack_buf[..text.len()]
        } else {
            let mut n = 0usize;
            let mut overflow = false;
            for ch in text.chars() {
                let len = ch.len_utf16();
                if n + len > stack_buf.len() {
                    overflow = true;
                    break;
                }
                ch.encode_utf16(&mut stack_buf[n..n + len]);
                n += len;
            }
            if overflow {
                heap_buf = text.encode_utf16().collect();
                &mut heap_buf
            } else {
                &mut stack_buf[..n]
            }
        };

        let mut sz = SIZE::default();
        // SAFETY: private offscreen DC and DIB section sized `TEXT_SCRATCH_W x TEXT_SCRATCH_H`.
        let (bw, bh) = unsafe {
            let old = SelectObject(self.hdc, f.into());
            let _ = GetTextExtentPoint32W(self.hdc, wide, &mut sz);
            let bw = ((sz.cx + pad * 2 + 8) as usize).min(TEXT_SCRATCH_W);
            let bh = ((sz.cy + pad * 2 + 6) as usize).min(TEXT_SCRATCH_H);
            // Clear only the active bounding rows of our scratch DIB.
            for row in 0..bh {
                std::ptr::write_bytes(self.bits.add(row * TEXT_SCRATCH_W), 0, bw);
            }
            let mut rc = RECT {
                left: pad,
                top: pad,
                right: bw as i32,
                bottom: bh as i32,
            };
            SetTextColor(self.hdc, COLORREF(0x00FF_FFFF));
            DrawTextW(
                self.hdc,
                wide,
                &mut rc,
                DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_NOCLIP,
            );
            SelectObject(self.hdc, old);
            (bw, bh)
        };

        // Cross-populate `measure_cache` so subsequent `measure()` calls need zero GDI syscalls.
        if cache_glyph && text.len() <= 160 {
            let mkey = fnv1a_text_key(style_id, px_h, bold, 0, text);
            if !self.measure_cache.contains_key(&mkey) {
                self.evict_measure_cache_if_full();
                self.measure_cache.insert(
                    mkey,
                    CachedMeasure {
                        text: text.to_owned(),
                        style: style_id,
                        px_h,
                        bold,
                        w: sz.cx,
                        h: sz.cy.max(px_h),
                        last_use: seq,
                    },
                );
            }
        }

        // Extract clean 0..255 anti-aliased luminance coverage mask.
        for row in 0..bh {
            let src_off = row * TEXT_SCRATCH_W;
            for col in 0..bw {
                // SAFETY: within `TEXT_SCRATCH_W * TEXT_SCRATCH_H`.
                let px = unsafe { *self.bits.add(src_off + col) };
                let r = ((px >> 16) & 0xFF) as u8;
                let g = ((px >> 8) & 0xFF) as u8;
                let b = (px & 0xFF) as u8;
                self.mask[src_off + col] = r.max(g).max(b);
            }
        }

        // Optional silky anti-aliased dark outline (`SET_TEXT_OUTLINE()` for Pricedown titles!).
        let has_outline = outline_rad > 0 && outline_col.is_some();
        if has_outline {
            let rad = outline_rad;
            let r2 = rad * rad + 1;
            for row in 0..bh {
                let row_off = row * TEXT_SCRATCH_W;
                let y0 = row.saturating_sub(rad as usize);
                let y1 = (row + rad as usize).min(bh - 1);
                for col in 0..bw {
                    let mut best = 0u8;
                    let x0 = col.saturating_sub(rad as usize);
                    let x1 = (col + rad as usize).min(bw - 1);
                    for sy in y0..=y1 {
                        let dy = sy as i32 - row as i32;
                        let sy_off = sy * TEXT_SCRATCH_W;
                        for sx in x0..=x1 {
                            let dx = sx as i32 - col as i32;
                            if dx * dx + dy * dy <= r2 {
                                let v = self.mask[sy_off + sx];
                                if v > best {
                                    best = v;
                                    if best == 255 {
                                        break;
                                    }
                                }
                            }
                        }
                        if best == 255 {
                            break;
                        }
                    }
                    self.outline[row_off + col] = best;
                }
            }
        }

        // Pack tight `bw * bh` alpha buffers and cache for zero-GDI subsequent frames.
        if cache_glyph && text.len() <= 160 && bw * bh <= 65_536 {
            let mut packed_mask = vec![0u8; bw * bh];
            for row in 0..bh {
                let src_off = row * TEXT_SCRATCH_W;
                packed_mask[row * bw..(row + 1) * bw]
                    .copy_from_slice(&self.mask[src_off..src_off + bw]);
            }
            let packed_outline = if has_outline {
                let mut po = vec![0u8; bw * bh];
                for row in 0..bh {
                    let src_off = row * TEXT_SCRATCH_W;
                    po[row * bw..(row + 1) * bw]
                        .copy_from_slice(&self.outline[src_off..src_off + bw]);
                }
                po
            } else {
                Vec::new()
            };
            self.evict_glyph_cache_if_full();
            let run = CachedGlyphRun {
                text: text.to_owned(),
                style: style_id,
                px_h,
                bold,
                outline_rad,
                bw,
                bh,
                pad,
                advance_x: sz.cx,
                mask: packed_mask,
                outline: packed_outline,
                last_use: seq,
            };
            Self::composite_cached_run(canvas, &run, x, y, color, outline_col);
            self.glyph_cache.insert(key, run);
            return sz.cx;
        }

        let ox = x - pad;
        let oy = y - pad;
        canvas.mark_dirty(ox, oy, ox + bw as i32, oy + bh as i32);

        if let Some(oc) = outline_col
            && has_outline
        {
            for row in 0..bh {
                let py = oy + row as i32;
                if py < 0 || py >= CANVAS_H as i32 {
                    continue;
                }
                let row_off = row * TEXT_SCRATCH_W;
                let dst_row = py as usize * CANVAS_W;
                for col in 0..bw {
                    let m = self.outline[row_off + col];
                    if m == 0 {
                        continue;
                    }
                    let px = ox + col as i32;
                    if px < 0 || px >= CANVAS_W as i32 {
                        continue;
                    }
                    let a = ((u32::from(oc.a) * u32::from(m) + 127) / 255) as u8;
                    let idx = dst_row + px as usize;
                    canvas.pixels[idx] = blend_premul(canvas.pixels[idx], oc.r, oc.g, oc.b, a);
                }
            }
        }

        // Composite main anti-aliased glyph coverage.
        for row in 0..bh {
            let py = oy + row as i32;
            if py < 0 || py >= CANVAS_H as i32 {
                continue;
            }
            let row_off = row * TEXT_SCRATCH_W;
            let dst_row = py as usize * CANVAS_W;
            for col in 0..bw {
                let m = self.mask[row_off + col];
                if m == 0 {
                    continue;
                }
                let px = ox + col as i32;
                if px < 0 || px >= CANVAS_W as i32 {
                    continue;
                }
                let a = ((u32::from(color.a) * u32::from(m) + 127) / 255) as u8;
                let idx = dst_row + px as usize;
                canvas.pixels[idx] = blend_premul(canvas.pixels[idx], color.r, color.g, color.b, a);
            }
        }

        sz.cx
    }
}

type ShadowCacheKey = (i32, i32, u32, i32, i32, u32, u8);

struct CachedShadowMask {
    key: ShadowCacheKey,
    /// Relative `(px - x, py - y, alpha)` exterior shadow fringe pixels.
    pixels: Vec<(i16, i16, u8)>,
}

const MAX_SHADOW_CACHE: usize = 4;

type GlareCacheKey = (i32, i32, u32, u32, i32);

struct CachedGlare {
    key: GlareCacheKey,
    /// Non-zero `(rx, ry, white_alpha, black_alpha)` pixels in header-local coordinates.
    pixels: Vec<(u16, u16, u8, u8)>,
}

#[inline]
fn union_rects(a: Option<[usize; 4]>, b: Option<[usize; 4]>) -> Option<[usize; 4]> {
    match (a, b) {
        (Some([ax0, ay0, ax1, ay1]), Some([bx0, by0, bx1, by1])) => {
            Some([ax0.min(bx0), ay0.min(by0), ax1.max(bx1), ay1.max(by1)])
        }
        (Some(r), None) | (None, Some(r)) => Some(r),
        (None, None) => None,
    }
}

/// 1920x1080 premultiplied-BGRA drawing surface with smooth vector primitives
/// and exact dirty-rect tracking for minimal CPU clear & GPU partial upload.
pub struct Canvas {
    pub pixels: Vec<u32>,
    dirty_rect: Option<[usize; 4]>,
    shadow_cache: Vec<CachedShadowMask>,
    glare_cache: Option<CachedGlare>,
}

impl Canvas {
    pub fn new() -> Self {
        Self {
            pixels: vec![0u32; CANVAS_W * CANVAS_H],
            dirty_rect: None,
            shadow_cache: Vec::with_capacity(MAX_SHADOW_CACHE),
            glare_cache: None,
        }
    }

    pub fn clear(&mut self) {
        self.pixels.fill(0);
        self.dirty_rect = None;
    }

    /// Clears only `[x0, y0, x1, y1]` (half-open pixels) to transparent black.
    pub fn clear_rect(&mut self, [x0, y0, x1, y1]: [usize; 4]) {
        let x0 = x0.min(CANVAS_W);
        let y0 = y0.min(CANVAS_H);
        let x1 = x1.min(CANVAS_W);
        let y1 = y1.min(CANVAS_H);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        if x0 == 0 && x1 == CANVAS_W {
            self.pixels[y0 * CANVAS_W..y1 * CANVAS_W].fill(0);
        } else {
            for py in y0..y1 {
                let row = py * CANVAS_W;
                self.pixels[row + x0..row + x1].fill(0);
            }
        }
    }

    /// Expands this frame's dirty bounding rectangle by half-open `[x0, y0, x1, y1]`.
    #[inline]
    pub fn mark_dirty(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        let cx0 = x0.clamp(0, CANVAS_W as i32) as usize;
        let cy0 = y0.clamp(0, CANVAS_H as i32) as usize;
        let cx1 = x1.clamp(0, CANVAS_W as i32) as usize;
        let cy1 = y1.clamp(0, CANVAS_H as i32) as usize;
        if cx0 >= cx1 || cy0 >= cy1 {
            return;
        }
        self.dirty_rect = Some(match self.dirty_rect {
            Some([ax0, ay0, ax1, ay1]) => [ax0.min(cx0), ay0.min(cy0), ax1.max(cx1), ay1.max(cy1)],
            None => [cx0, cy0, cx1, cy1],
        });
    }

    #[inline(always)]
    fn blend_px(&mut self, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
        if x < 0 || y < 0 || x >= CANVAS_W as i32 || y >= CANVAS_H as i32 || a == 0 {
            return;
        }
        let idx = y as usize * CANVAS_W + x as usize;
        self.pixels[idx] = blend_premul(self.pixels[idx], r, g, b, a);
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgba) {
        if c.a == 0 || w <= 0 || h <= 0 {
            return;
        }
        let x0 = x.max(0) as usize;
        let y0 = y.max(0) as usize;
        let x1 = (x + w).min(CANVAS_W as i32).max(0) as usize;
        let y1 = (y + h).min(CANVAS_H as i32).max(0) as usize;
        self.mark_dirty(x0 as i32, y0 as i32, x1 as i32, y1 as i32);
        let premul = pack_premul(c.r, c.g, c.b, c.a);
        for py in y0..y1 {
            let row = &mut self.pixels[py * CANVAS_W + x0..py * CANVAS_W + x1];
            if c.a == 255 {
                row.fill(premul);
            } else {
                for px in row {
                    *px = if *px == 0 {
                        premul
                    } else {
                        blend_premul(*px, c.r, c.g, c.b, c.a)
                    };
                }
            }
        }
    }

    /// Fast clipped opaque blit of a `w x h` `0xFF_RR_GG_BB` image into the canvas.
    pub fn blit_argb_opaque(&mut self, x: i32, y: i32, w: usize, h: usize, src: &[u32]) {
        if w == 0 || h == 0 || src.len() < w * h {
            return;
        }
        self.mark_dirty(x, y, x + w as i32, y + h as i32);
        for sy in 0..h {
            let dy = y + sy as i32;
            if dy < 0 || dy >= CANVAS_H as i32 {
                continue;
            }
            let src_row = sy * w;
            let dst_row = dy as usize * CANVAS_W;
            for sx in 0..w {
                let dx = x + sx as i32;
                if dx < 0 || dx >= CANVAS_W as i32 {
                    continue;
                }
                self.pixels[dst_row + dx as usize] = src[src_row + sx] | 0xFF00_0000;
            }
        }
    }

    /// GTA `CommonMenu` / `Gradient_Nav` clean vertical shading (1:1 GTA V sprite profile).
    pub fn fill_gradient_nav(&mut self, x: i32, y: i32, w: i32, h: i32, base: Rgba, gradients: bool) {
        if !gradients {
            self.fill_rect(x, y, w, h, base);
            return;
        }
        let x0 = x.max(0) as usize;
        let y0 = y.max(0) as usize;
        let x1 = (x + w).min(CANVAS_W as i32).max(0) as usize;
        let y1 = (y + h).min(CANVAS_H as i32).max(0) as usize;
        self.mark_dirty(x0 as i32, y0 as i32, x1 as i32, y1 as i32);
        let hf = h.max(1) as f32;
        for py in y0..y1 {
            let t = ((py as i32 - y) as f32 / hf).clamp(0.0, 1.0);
            // CommonMenu/Gradient_Nav reads almost flat in-game: a gentle 1.00x -> 0.86x falloff.
            let mul = 1.0 - 0.14 * t;
            let r = (f32::from(base.r) * mul).clamp(0.0, 255.0) as u8;
            let g = (f32::from(base.g) * mul).clamp(0.0, 255.0) as u8;
            let b = (f32::from(base.b) * mul).clamp(0.0, 255.0) as u8;
            let row = &mut self.pixels[py * CANVAS_W + x0..py * CANVAS_W + x1];
            for px in row {
                *px = blend_premul(*px, r, g, b, base.a);
            }
        }
    }

    /// GTA `CommonMenu` / `Gradient_Bgd` dark translucent gradient (`Menu.cpp` line 439).
    pub fn fill_gradient_bg(&mut self, x: i32, y: i32, w: i32, h: i32, base: Rgba, gradients: bool) {
        if !gradients || base.r >= 20 || base.g >= 20 || base.b >= 20 {
            self.fill_rect(x, y, w, h, base);
            return;
        }
        let x0 = x.max(0) as usize;
        let y0 = y.max(0) as usize;
        let x1 = (x + w).min(CANVAS_W as i32).max(0) as usize;
        let y1 = (y + h).min(CANVAS_H as i32).max(0) as usize;
        self.mark_dirty(x0 as i32, y0 as i32, x1 as i32, y1 as i32);
        let hf = h.max(1) as f32;
        for py in y0..y1 {
            let t = ((py as i32 - y) as f32 / hf).clamp(0.0, 1.0);
            // CommonMenu/Gradient_Bgd carries its own alpha: the world stays clearly visible
            // through the list in real Menyoo (~70% at the top easing to ~60% at the bottom).
            let a = (f32::from(base.a) * (0.90 - 0.14 * t)).clamp(0.0, 255.0) as u8;
            let row = &mut self.pixels[py * CANVAS_W + x0..py * CANVAS_W + x1];
            for px in row {
                *px = blend_premul(*px, 0, 0, 0, a);
            }
        }
    }

    /// Scaleform `MP_MENU_GLARE` as seen on Menyoo's titlebox: a large wireframe globe
    /// (rim, equator, two latitudes, curved meridians) in thick translucent darker strokes,
    /// sitting right of centre and clipped by the box, under a soft diagonal sheen.
    /// The meridians turn slowly (in-game they follow the camera heading).
    pub fn draw_titlebox_glare(&mut self, x: i32, y: i32, w: i32, h: i32, phase: f32) {
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(CANVAS_W as i32);
        let y1 = (y + h).min(CANVAS_H as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        self.mark_dirty(x0, y0, x1, y1);
        let wf = w.max(1) as f32;
        let hf = h.max(1) as f32;

        let gx = x as f32 + wf * 0.80;
        let gy = y as f32 + hf * 0.47;
        let gr = hf * 0.64;
        let half_stroke = (hf * 0.026).max(1.2);
        let max_r = gr + half_stroke + 1.0;
        let max_r_sq = max_r * max_r;
        let spin = (phase / 0.15).floor() * 0.15 * 0.25;
        // Visible meridian offsets (front hemisphere only), 60 degrees apart.
        let mut meridians = [0.0f32; 6];
        let mut m_len = 0usize;
        for k in 0..6 {
            let lon = spin + k as f32 * std::f32::consts::FRAC_PI_3;
            if lon.cos() > 0.0 {
                meridians[m_len] = lon.sin();
                m_len += 1;
            }
        }
        let meridians = &meridians[..m_len];

        for py in y0..y1 {
            let v = (py - y) as f32 / hf;
            let top = (1.0 - v).powi(3) * 0.10;
            let dy = py as f32 + 0.5 - gy;
            let dy_sq = dy * dy;
            let chord = (gr * gr - dy_sq).max(0.0).sqrt();
            for px in x0..x1 {
                let u = (px - x) as f32 / wf;

                // Soft sheen: brighter upper band plus a broad diagonal highlight.
                let diag = u * 0.8 + v * 0.6 - 0.55;
                let sheen = if diag.abs() < 0.85 {
                    (-diag * diag * 7.0).exp() * 0.08
                } else {
                    0.0
                };
                let light = top + sheen;
                if light > 0.01 {
                    self.blend_px(px, py, 255, 255, 255, (light * 255.0) as u8);
                }

                // Wireframe globe strokes (distance-to-line coverage, anti-aliased).
                let dx = px as f32 + 0.5 - gx;
                let d_sq = dx * dx + dy_sq;
                if d_sq > max_r_sq {
                    continue;
                }
                let d = d_sq.sqrt();
                let mut dist = (d - gr).abs();
                if d < gr {
                    dist = dist.min(dy.abs()); // equator
                    dist = dist.min((dy.abs() - gr * 0.5).abs()); // latitudes
                    for &s in meridians {
                        dist = dist.min((dx - s * chord).abs());
                    }
                }
                let cov = (half_stroke + 0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(px, py, 0, 0, 0, (cov * 34.0) as u8);
                }
            }
        }
    }

    /// Anti-aliased filled circle (for Menyoo's iconic green/red rank-globe toggle & Gamepad buttons).
    pub fn fill_circle(&mut self, cx: f32, cy: f32, radius: f32, color: Rgba) {
        let x0 = (cx - radius - 1.5).floor() as i32;
        let y0 = (cy - radius - 1.5).floor() as i32;
        let x1 = (cx + radius + 1.5).ceil() as i32;
        let y1 = (cy + radius + 1.5).ceil() as i32;
        self.mark_dirty(x0, y0, x1 + 1, y1 + 1);
        for py in y0..=y1 {
            for px in x0..=x1 {
                let d = ((px as f32 + 0.5 - cx).hypot(py as f32 + 0.5 - cy)) - radius;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let a = (f32::from(color.a) * cov) as u8;
                    self.blend_px(px, py, color.r, color.g, color.b, a);
                }
            }
        }
    }

    /// Single-pass anti-aliased circle ring stroke (replaces multi-segment `draw_line` rings).
    pub fn stroke_circle(&mut self, cx: f32, cy: f32, radius: f32, thickness: f32, color: Rgba) {
        if color.a == 0 || radius <= 0.0 || thickness <= 0.0 {
            return;
        }
        let half_t = thickness * 0.5;
        let outer = radius + half_t + 1.5;
        let inner = (radius - half_t - 1.5).max(0.0);
        let inner_sq = inner * inner;
        let outer_sq = outer * outer;
        let x0 = (cx - outer).floor().max(0.0) as i32;
        let y0 = (cy - outer).floor().max(0.0) as i32;
        let x1 = (cx + outer).ceil().min(CANVAS_W as f32 - 1.0) as i32;
        let y1 = (cy + outer).ceil().min(CANVAS_H as f32 - 1.0) as i32;
        if x0 > x1 || y0 > y1 {
            return;
        }
        self.mark_dirty(x0, y0, x1 + 1, y1 + 1);
        for py in y0..=y1 {
            let dy = py as f32 + 0.5 - cy;
            let dy_sq = dy * dy;
            for px in x0..=x1 {
                let dx = px as f32 + 0.5 - cx;
                let d_sq = dx * dx + dy_sq;
                if d_sq < inner_sq || d_sq > outer_sq {
                    continue;
                }
                let dist = (d_sq.sqrt() - radius).abs() - half_t;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let a = (f32::from(color.a) * cov) as u8;
                    self.blend_px(px, py, color.r, color.g, color.b, a);
                }
            }
        }
    }

    /// Single-pass horizontal linear gradient rectangle (1 `mark_dirty`, tight row loop).
    #[allow(clippy::too_many_arguments)]
    pub fn fill_horizontal_gradient_rect(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        span_w: i32,
        c0: Rgba,
        c1: Rgba,
        alpha: u8,
    ) {
        if w <= 0 || h <= 0 || alpha == 0 {
            return;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(CANVAS_W as i32);
        let y1 = (y + h).min(CANVAS_H as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        self.mark_dirty(x0, y0, x1, y1);
        let denom = span_w.max(1) as f32;
        for px in x0..x1 {
            let t = ((px - x) as f32 / denom).clamp(0.0, 1.0);
            let r = (f32::from(c0.r) * (1.0 - t) + f32::from(c1.r) * t) as u8;
            let g = (f32::from(c0.g) * (1.0 - t) + f32::from(c1.g) * t) as u8;
            let b = (f32::from(c0.b) * (1.0 - t) + f32::from(c1.b) * t) as u8;
            let col_idx = px as usize;
            for py in y0..y1 {
                let idx = py as usize * CANVAS_W + col_idx;
                self.pixels[idx] = blend_premul(self.pixels[idx], r, g, b, alpha);
            }
        }
    }

    /// Menyoo's `mprankbadge / rankglobe_21x21_colour` ON (green) / OFF (red) toggle globe.
    /// Colours from `Menu.cpp` lines 1304 & 1314: ON=(102,255,102,250), OFF=(255,102,102,250).
    /// The square 21x21 texture is stretched into Menyoo's 0.022 x 0.030 sprite box, so the
    /// globe reads as a slightly wide oval: a solid tinted disc with darker grid lines.
    pub fn draw_rank_globe(&mut self, cx: f32, cy: f32, radius: f32, on: bool) {
        let (r, g, b): (u8, u8, u8) = if on { (102, 255, 102) } else { (255, 102, 102) };
        let (lr, lg, lb) = (
            (f32::from(r) * 0.58) as u8,
            (f32::from(g) * 0.58) as u8,
            (f32::from(b) * 0.58) as u8,
        );
        let ry = radius;
        let rx = radius * 1.3;
        let half_line = 0.85f32; // px
        let x0 = (cx - rx - 1.5).floor() as i32;
        let y0 = (cy - ry - 1.5).floor() as i32;
        let x1 = (cx + rx + 1.5).ceil() as i32;
        let y1 = (cy + ry + 1.5).ceil() as i32;
        self.mark_dirty(x0, y0, x1 + 1, y1 + 1);
        for py in y0..=y1 {
            for px in x0..=x1 {
                let dx = px as f32 + 0.5 - cx;
                let dy = py as f32 + 0.5 - cy;
                let nx = dx / rx;
                let ny = dy / ry;
                let n = nx.hypot(ny);
                // Approximate pixel distance to the oval edge for anti-aliasing.
                let edge_px = (1.0 - n) * ry;
                let cov = (edge_px + 0.5).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                self.blend_px(px, py, r, g, b, (250.0 * cov) as u8);

                // Grid: rim, equator, two latitudes, centre meridian, two curved meridians.
                let half_w = (1.0 - ny * ny).max(0.0).sqrt();
                let mut d = edge_px.abs();
                d = d.min(dy.abs());
                d = d.min((dy.abs() - ry * 0.5).abs());
                d = d.min(dx.abs());
                d = d.min((dx.abs() - rx * 0.55 * half_w).abs());
                let line = (half_line + 0.5 - d).clamp(0.0, 1.0) * cov;
                if line > 0.0 {
                    self.blend_px(px, py, lr, lg, lb, (235.0 * line) as u8);
                }
            }
        }
    }

    /// Analytical vector PlayStation (DualSense / DualShock) face-button badge centered on `(cx, cy)`.
    /// Renders a dark circular cap with subtle rim + anti-aliased SDF Cross/Circle/Square/Triangle glyph
    /// (zero font dependency, razor-sharp at 1080p & 4K).
    pub(crate) fn draw_ps_button(&mut self, cx: f32, cy: f32, kind: PsGlyph) {
        const CAP_R: f32 = 11.0;
        let x0 = (cx - CAP_R - 2.0).floor() as i32;
        let y0 = (cy - CAP_R - 2.0).floor() as i32;
        let x1 = (cx + CAP_R + 2.0).ceil() as i32;
        let y1 = (cy + CAP_R + 2.0).ceil() as i32;
        self.mark_dirty(x0, y0, x1 + 1, y1 + 1);

        let (ir, ig, ib) = match kind {
            PsGlyph::Cross => (112u8, 178u8, 255u8),    // PlayStation Blue Cross
            PsGlyph::Circle => (255u8, 102u8, 102u8),   // PlayStation Coral/Red Circle
            PsGlyph::Square => (236u8, 130u8, 212u8),   // PlayStation Pink Square
            PsGlyph::Triangle => (74u8, 222u8, 165u8),  // PlayStation Mint Triangle
        };

        for py in y0..=y1 {
            for px in x0..=x1 {
                let lx = (px as f32 + 0.5) - cx;
                let ly = (py as f32 + 0.5) - cy;
                let dist_c = lx.hypot(ly);
                let cap_cov = (CAP_R + 0.5 - dist_c).clamp(0.0, 1.0);
                if cap_cov <= 0.0 {
                    continue;
                }
                // Dark obsidian DualSense cap with crisp subtle rim highlight.
                self.blend_px(px, py, 20, 25, 38, (246.0 * cap_cov) as u8);
                let rim_cov = (0.95 - (dist_c - (CAP_R - 0.85)).abs()).clamp(0.0, 1.0) * cap_cov;
                if rim_cov > 0.0 {
                    self.blend_px(px, py, 226, 232, 240, (92.0 * rim_cov) as u8);
                }

                let sd = match kind {
                    PsGlyph::Cross => {
                        let d1 = sd_seg(lx, ly, -4.3, -4.3, 4.3, 4.3, 1.15);
                        let d2 = sd_seg(lx, ly, -4.3, 4.3, 4.3, -4.3, 1.15);
                        d1.min(d2)
                    }
                    PsGlyph::Circle => sd_ring(lx, ly, 0.0, 0.0, 4.55, 1.12),
                    PsGlyph::Square => {
                        let outer = sd_round_box(lx, ly, 0.0, 0.0, 4.35, 4.35, 0.55);
                        let inner = sd_round_box(lx, ly, 0.0, 0.0, 2.55, 2.55, 0.25);
                        outer.max(-inner)
                    }
                    PsGlyph::Triangle => {
                        let a = (0.0f32, -4.8f32);
                        let b = (-4.6f32, 3.5f32);
                        let c = (4.6f32, 3.5f32);
                        sd_seg(lx, ly, a.0, a.1, b.0, b.1, 1.05)
                            .min(sd_seg(lx, ly, b.0, b.1, c.0, c.1, 1.05))
                            .min(sd_seg(lx, ly, c.0, c.1, a.0, a.1, 1.05))
                    }
                };
                let ink_cov = (0.5 - sd).clamp(0.0, 1.0) * cap_cov;
                if ink_cov > 0.0 {
                    self.blend_px(px, py, ir, ig, ib, (255.0 * ink_cov) as u8);
                }
            }
        }
    }

    /// `CommonMenu/shop_arrows_upANDdown`: a flat outline `^` over a `v`, centred on `(cx, cy)`.
    pub fn draw_scroll_arrows(&mut self, cx: f32, cy: f32, c: Rgba) {
        const HALF_W: f32 = 8.0;
        const HALF_H: f32 = 2.6;
        const OFFSET: f32 = 5.0;
        const STROKE: f32 = 2.2;
        for (mid, tip_dir) in [(cy - OFFSET, -1.0f32), (cy + OFFSET, 1.0)] {
            let tip = mid + tip_dir * HALF_H;
            let base = mid - tip_dir * HALF_H;
            self.draw_line(cx - HALF_W, base, cx, tip, STROKE, c);
            self.draw_line(cx, tip, cx + HALF_W, base, STROKE, c);
        }
    }

    /// Anti-aliased solid filled triangle (exact `CommonMenu/arrowleft`, `arrowright`, `shop_arrows_upANDdown`).
    pub fn fill_triangle(&mut self, p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), c: Rgba) {
        if c.a == 0 {
            return;
        }
        let min_x = p0.0.min(p1.0).min(p2.0).floor() as i32 - 1;
        let max_x = p0.0.max(p1.0).max(p2.0).ceil() as i32 + 1;
        let min_y = p0.1.min(p1.1).min(p2.1).floor() as i32 - 1;
        let max_y = p0.1.max(p1.1).max(p2.1).ceil() as i32 + 1;
        let area = (p1.0 - p0.0) * (p2.1 - p0.1) - (p2.0 - p0.0) * (p1.1 - p0.1);
        if area.abs() < 1e-4 {
            return;
        }
        self.mark_dirty(min_x, min_y, max_x + 1, max_y + 1);
        let sign = if area > 0.0 { 1.0 } else { -1.0 };
        let edge_dist = |a: (f32, f32), b: (f32, f32), x: f32, y: f32| -> f32 {
            let ex = b.0 - a.0;
            let ey = b.1 - a.1;
            let len = ex.hypot(ey).max(1e-4);
            ((x - a.0) * ey - (y - a.1) * ex) * (-sign) / len
        };
        for py in min_y..=max_y {
            for px in min_x..=max_x {
                let fx = px as f32 + 0.5;
                let fy = py as f32 + 0.5;
                let d0 = edge_dist(p0, p1, fx, fy);
                let d1 = edge_dist(p1, p2, fx, fy);
                let d2 = edge_dist(p2, p0, fx, fy);
                let d = d0.min(d1).min(d2);
                let cov = (d + 0.5).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(px, py, c.r, c.g, c.b, (f32::from(c.a) * cov) as u8);
                }
            }
        }
    }

    /// Crisp checkmark (`TICKOL::TICK`) drawn with thick anti-aliased segments.
    pub fn draw_tick(&mut self, cx: f32, cy: f32, size: f32, c: Rgba) {
        self.draw_line(cx - size * 0.55, cy + size * 0.05, cx - size * 0.12, cy + size * 0.48, 2.5, c);
        self.draw_line(cx - size * 0.12, cy + size * 0.48, cx + size * 0.60, cy - size * 0.42, 2.5, c);
    }

    pub fn draw_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, thickness: f32, c: Rgba) {
        let half = thickness * 0.5;
        let min_x = (x0.min(x1) - half - 1.5).floor() as i32;
        let max_x = (x0.max(x1) + half + 1.5).ceil() as i32;
        let min_y = (y0.min(y1) - half - 1.5).floor() as i32;
        let max_y = (y0.max(y1) + half + 1.5).ceil() as i32;
        self.mark_dirty(min_x, min_y, max_x + 1, max_y + 1);
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len2 = (dx * dx + dy * dy).max(1e-4);
        for py in min_y..=max_y {
            for px in min_x..=max_x {
                let fx = px as f32 + 0.5;
                let fy = py as f32 + 0.5;
                let t = (((fx - x0) * dx + (fy - y0) * dy) / len2).clamp(0.0, 1.0);
                let dist = (fx - (x0 + t * dx)).hypot(fy - (y0 + t * dy));
                let cov = (half + 0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(px, py, c.r, c.g, c.b, (f32::from(c.a) * cov) as u8);
                }
            }
        }
    }

    /// Solid `CommonMenu` arrow triangle (dir: 0=up, 1=down, 2=left, 3=right).
    pub fn draw_chevron(&mut self, cx: f32, cy: f32, size: f32, dir: u8, c: Rgba) {
        match dir {
            0 => self.fill_triangle(
                (cx, cy - size * 0.55),
                (cx - size * 0.95, cy + size * 0.45),
                (cx + size * 0.95, cy + size * 0.45),
                c,
            ),
            1 => self.fill_triangle(
                (cx, cy + size * 0.55),
                (cx - size * 0.95, cy - size * 0.45),
                (cx + size * 0.95, cy - size * 0.45),
                c,
            ),
            2 => self.fill_triangle(
                (cx - size * 0.55, cy),
                (cx + size * 0.50, cy - size * 0.85),
                (cx + size * 0.50, cy + size * 0.85),
                c,
            ),
            _ => self.fill_triangle(
                (cx + size * 0.55, cy),
                (cx - size * 0.50, cy - size * 0.85),
                (cx - size * 0.50, cy + size * 0.85),
                c,
            ),
        }
    }

    /// Anti-aliased SDF rounded rectangle with equal corner radius `r`.
    pub fn fill_rounded_rect(&mut self, x: i32, y: i32, w: i32, h: i32, r: f32, c: Rgba) {
        self.fill_rounded_rect_corners(x, y, w, h, r, r, r, r, c);
    }

    /// Anti-aliased SDF rounded rectangle with independent corner radii `(tl, tr, br, bl)`.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_rounded_rect_corners(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        tl: f32,
        tr: f32,
        br: f32,
        bl: f32,
        c: Rgba,
    ) {
        if c.a == 0 || w <= 0 || h <= 0 {
            return;
        }
        let max_r = (w.min(h) as f32) * 0.5;
        let tl = tl.clamp(0.0, max_r);
        let tr = tr.clamp(0.0, max_r);
        let br = br.clamp(0.0, max_r);
        let bl = bl.clamp(0.0, max_r);

        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(CANVAS_W as i32);
        let y1 = (y + h).min(CANVAS_H as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        self.mark_dirty(x0, y0, x1, y1);

        let top_band = y + tl.max(tr).ceil() as i32 + 1;
        let bot_band = (y + h) - bl.max(br).ceil() as i32 - 1;
        let fx = x as f32;
        let fy = y as f32;
        let fw = w as f32;
        let fh = h as f32;
        let premul = pack_premul(c.r, c.g, c.b, c.a);

        for py in y0..y1 {
            if py >= top_band && py < bot_band {
                let row = &mut self.pixels[py as usize * CANVAS_W + x0 as usize..py as usize * CANVAS_W + x1 as usize];
                if c.a == 255 {
                    row.fill(premul);
                } else {
                    for px in row {
                        *px = if *px == 0 {
                            premul
                        } else {
                            blend_premul(*px, c.r, c.g, c.b, c.a)
                        };
                    }
                }
                continue;
            }
            let pfy = py as f32 + 0.5;
            let row_off = py as usize * CANVAS_W;
            for px in x0..x1 {
                let sdf = rounded_box_sdf(px as f32 + 0.5, pfy, fx, fy, fw, fh, tl, tr, br, bl);
                let cov = (0.5 - sdf).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                let a = (f32::from(c.a) * cov + 0.5) as u8;
                let idx = row_off + px as usize;
                self.pixels[idx] = blend_premul(self.pixels[idx], c.r, c.g, c.b, a);
            }
        }
    }

    /// Smooth vertical or diagonal gradient clipped to an anti-aliased SDF rounded rectangle.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_rounded_gradient(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        tl: f32,
        tr: f32,
        br: f32,
        bl: f32,
        c0: Rgba,
        c1: Rgba,
        diagonal: bool,
    ) {
        if (c0.a == 0 && c1.a == 0) || w <= 0 || h <= 0 {
            return;
        }
        let max_r = (w.min(h) as f32) * 0.5;
        let tl = tl.clamp(0.0, max_r);
        let tr = tr.clamp(0.0, max_r);
        let br = br.clamp(0.0, max_r);
        let bl = bl.clamp(0.0, max_r);

        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(CANVAS_W as i32);
        let y1 = (y + h).min(CANVAS_H as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        self.mark_dirty(x0, y0, x1, y1);

        let fx = x as f32;
        let fy = y as f32;
        let fw = w as f32;
        let fh = h as f32;
        let top_band = y + tl.max(tr).ceil() as i32 + 1;
        let bot_band = (y + h) - bl.max(br).ceil() as i32 - 1;

        for py in y0..y1 {
            let pfy = py as f32 + 0.5;
            let v = ((pfy - fy) / fh).clamp(0.0, 1.0);
            let row_off = py as usize * CANVAS_W;
            let interior_row = py >= top_band && py < bot_band;
            for px in x0..x1 {
                let cov = if interior_row {
                    1.0
                } else {
                    let sdf = rounded_box_sdf(px as f32 + 0.5, pfy, fx, fy, fw, fh, tl, tr, br, bl);
                    (0.5 - sdf).clamp(0.0, 1.0)
                };
                if cov <= 0.0 {
                    continue;
                }
                let t = if diagonal {
                    let u = ((px as f32 + 0.5 - fx) / fw).clamp(0.0, 1.0);
                    (u * 0.36 + v * 0.64).clamp(0.0, 1.0)
                } else {
                    v
                };
                let r = lerp_u8(c0.r, c1.r, t);
                let g = lerp_u8(c0.g, c1.g, t);
                let b = lerp_u8(c0.b, c1.b, t);
                let base_a = lerp_u8(c0.a, c1.a, t);
                let a = (f32::from(base_a) * cov + 0.5) as u8;
                let idx = row_off + px as usize;
                self.pixels[idx] = blend_premul(self.pixels[idx], r, g, b, a);
            }
        }
    }

    /// Anti-aliased SDF rounded border stroke inset inside `(x, y, w, h)`.
    #[allow(clippy::too_many_arguments)]
    pub fn stroke_rounded_rect(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        tl: f32,
        tr: f32,
        br: f32,
        bl: f32,
        thickness: f32,
        c: Rgba,
    ) {
        if c.a == 0 || w <= 0 || h <= 0 || thickness <= 0.0 {
            return;
        }
        let max_r = (w.min(h) as f32) * 0.5;
        let tl = tl.clamp(0.0, max_r);
        let tr = tr.clamp(0.0, max_r);
        let br = br.clamp(0.0, max_r);
        let bl = bl.clamp(0.0, max_r);

        let x0 = (x - 1).max(0);
        let y0 = (y - 1).max(0);
        let x1 = (x + w + 1).min(CANVAS_W as i32);
        let y1 = (y + h + 1).min(CANVAS_H as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        self.mark_dirty(x0, y0, x1, y1);

        let fx = x as f32;
        let fy = y as f32;
        let fw = w as f32;
        let fh = h as f32;
        let half_t = thickness * 0.5;
        let inset_skip_y0 = y + tl.max(tr).ceil() as i32 + thickness.ceil() as i32 + 2;
        let inset_skip_y1 = (y + h) - bl.max(br).ceil() as i32 - thickness.ceil() as i32 - 2;
        let skip_x0 = x + thickness.ceil() as i32 + 2;
        let skip_x1 = (x + w) - thickness.ceil() as i32 - 2;

        for py in y0..y1 {
            let pfy = py as f32 + 0.5;
            let row_off = py as usize * CANVAS_W;
            let can_skip_mid = py >= inset_skip_y0 && py < inset_skip_y1 && skip_x0 < skip_x1;
            let mut px = x0;
            while px < x1 {
                if can_skip_mid && px == skip_x0 {
                    px = skip_x1;
                    continue;
                }
                let sdf = rounded_box_sdf(px as f32 + 0.5, pfy, fx, fy, fw, fh, tl, tr, br, bl);
                let ring = (sdf + half_t).abs() - half_t;
                let cov = (0.5 - ring).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let a = (f32::from(c.a) * cov + 0.5) as u8;
                    let idx = row_off + px as usize;
                    self.pixels[idx] = blend_premul(self.pixels[idx], c.r, c.g, c.b, a);
                }
                px += 1;
            }
        }
    }

    /// Soft ambient Gaussian-like drop shadow behind a rounded card (only shades exterior fringe).
    /// Caches up to 4 precomputed card-shadow masks so repeated frames skip SDF `hypot()` math.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_soft_shadow(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        r: f32,
        dx: i32,
        dy: i32,
        blur: f32,
        max_alpha: u8,
    ) {
        if max_alpha == 0 || w <= 0 || h <= 0 || blur <= 0.5 {
            return;
        }
        let sx = x + dx;
        let sy = y + dy;
        let pad = blur.ceil() as i32 + 2;
        let x0 = (sx - pad).max(0);
        let y0 = (sy - pad).max(0);
        let x1 = (sx + w + pad).min(CANVAS_W as i32);
        let y1 = (sy + h + pad).min(CANVAS_H as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        self.mark_dirty(x0, y0, x1, y1);

        let rc = r.clamp(0.0, (w.min(h) as f32) * 0.5);
        let key: ShadowCacheKey = (w, h, rc.to_bits(), dx, dy, blur.to_bits(), max_alpha);
        if let Some(pos) = self.shadow_cache.iter().position(|c| c.key == key) {
            let last = self.shadow_cache.len() - 1;
            if pos != last {
                self.shadow_cache.swap(pos, last);
            }
            let cached_len = self.shadow_cache[last].pixels.len();
            for i in 0..cached_len {
                let (rx, ry, a) = self.shadow_cache[last].pixels[i];
                let px = x + i32::from(rx);
                let py = y + i32::from(ry);
                if px >= 0 && py >= 0 && px < CANVAS_W as i32 && py < CANVAS_H as i32 {
                    let idx = py as usize * CANVAS_W + px as usize;
                    self.pixels[idx] = blend_premul(self.pixels[idx], 0, 0, 0, a);
                }
            }
            return;
        }

        // Compute shadow mask once in card-local coordinates `(0, 0, w, h)` and cache it.
        let fx = dx as f32;
        let fy = dy as f32;
        let fw = w as f32;
        let fh = h as f32;
        let card_in_x0 = rc.ceil() as i32 + 2;
        let card_in_x1 = w - rc.ceil() as i32 - 2;
        let card_in_y0 = rc.ceil() as i32 + 2;
        let card_in_y1 = h - rc.ceil() as i32 - 2;
        let lx0 = dx - pad;
        let ly0 = dy - pad;
        let lx1 = dx + w + pad;
        let ly1 = dy + h + pad;

        let mut cached = Vec::with_capacity(((w + h) * pad * 2).max(256) as usize);
        for ry in ly0..ly1 {
            let pfy = ry as f32 + 0.5;
            let py = y + ry;
            let py_ok = py >= 0 && py < CANVAS_H as i32;
            let row_off = if py_ok { py as usize * CANVAS_W } else { 0 };
            let skip_row = ry >= card_in_y0 && ry < card_in_y1 && card_in_x0 < card_in_x1;
            let mut rx = lx0;
            while rx < lx1 {
                if skip_row && rx == card_in_x0 {
                    rx = card_in_x1;
                    continue;
                }
                let sdf = rounded_box_sdf(rx as f32 + 0.5, pfy, fx, fy, fw, fh, rc, rc, rc, rc);
                if sdf < blur {
                    let t = (sdf.max(0.0)) / blur;
                    let falloff = (1.0 - t) * (1.0 - t);
                    let a = (f32::from(max_alpha) * falloff * 0.85) as u8;
                    if a > 0 {
                        if let (Ok(rx16), Ok(ry16)) = (i16::try_from(rx), i16::try_from(ry)) {
                            cached.push((rx16, ry16, a));
                        }
                        if py_ok {
                            let px = x + rx;
                            if px >= 0 && px < CANVAS_W as i32 {
                                let idx = row_off + px as usize;
                                self.pixels[idx] = blend_premul(self.pixels[idx], 0, 0, 0, a);
                            }
                        }
                    }
                }
                rx += 1;
            }
        }
        if self.shadow_cache.len() >= MAX_SHADOW_CACHE {
            self.shadow_cache.remove(0);
        }
        self.shadow_cache.push(CachedShadowMask { key, pixels: cached });
    }

    /// Rounded-corner opaque blit for 320x180 preview card PNG artwork.
    pub fn blit_argb_rounded(&mut self, x: i32, y: i32, w: usize, h: usize, r: f32, src: &[u32]) {
        if w == 0 || h == 0 || src.len() < w * h {
            return;
        }
        self.mark_dirty(x, y, x + w as i32, y + h as i32);
        let fx = x as f32;
        let fy = y as f32;
        let fw = w as f32;
        let fh = h as f32;
        let rc = r.clamp(0.0, fw.min(fh) * 0.5);
        let rc_i = rc.ceil() as usize + 1;
        for sy in 0..h {
            let dy = y + sy as i32;
            if dy < 0 || dy >= CANVAS_H as i32 {
                continue;
            }
            let src_row = sy * w;
            let dst_row = dy as usize * CANVAS_W;
            let corner_row = sy < rc_i || sy + rc_i >= h;
            let pfy = dy as f32 + 0.5;
            for sx in 0..w {
                let dx = x + sx as i32;
                if dx < 0 || dx >= CANVAS_W as i32 {
                    continue;
                }
                let px = src[src_row + sx];
                if !corner_row || (sx >= rc_i && sx + rc_i < w) {
                    self.pixels[dst_row + dx as usize] = px | 0xFF00_0000;
                } else {
                    let sdf = rounded_box_sdf(dx as f32 + 0.5, pfy, fx, fy, fw, fh, rc, rc, rc, rc);
                    let cov = (0.5 - sdf).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        let pr = ((px >> 16) & 0xFF) as u8;
                        let pg = ((px >> 8) & 0xFF) as u8;
                        let pb = (px & 0xFF) as u8;
                        let a = (255.0 * cov + 0.5) as u8;
                        let idx = dst_row + dx as usize;
                        self.pixels[idx] = blend_premul(self.pixels[idx], pr, pg, pb, a);
                    }
                }
            }
        }
    }

    /// Subtle animated glare & wireframe globe clipped cleanly to a top-rounded header card.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_titlebox_glare_rounded(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        tl: f32,
        tr: f32,
        phase: f32,
    ) {
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(CANVAS_W as i32);
        let y1 = (y + h).min(CANVAS_H as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        self.mark_dirty(x0, y0, x1, y1);
        let spin_bucket = (phase / 0.15).floor() as i32;
        let gkey: GlareCacheKey = (w, h, tl.to_bits(), tr.to_bits(), spin_bucket);
        if let Some(ref cached) = self.glare_cache
            && cached.key == gkey
        {
            for &(rx, ry, wa, ba) in &cached.pixels {
                let px = x + i32::from(rx);
                let py = y + i32::from(ry);
                if px >= x0 && px < x1 && py >= y0 && py < y1 {
                    let idx = py as usize * CANVAS_W + px as usize;
                    if wa > 0 {
                        self.pixels[idx] = blend_premul(self.pixels[idx], 255, 255, 255, wa);
                    }
                    if ba > 0 {
                        self.pixels[idx] = blend_premul(self.pixels[idx], 0, 0, 0, ba);
                    }
                }
            }
            return;
        }

        let wf = w.max(1) as f32;
        let hf = h.max(1) as f32;
        let top_corner_ly = tl.max(tr).ceil() as i32 + 1;

        let gx = wf * 0.82;
        let gy = hf * 0.48;
        let gr = hf * 0.62;
        let half_stroke = (hf * 0.022).max(1.1);
        let max_r = gr + half_stroke + 1.0;
        let max_r_sq = max_r * max_r;
        let spin = (spin_bucket as f32) * 0.15 * 0.22;
        let mut meridians = [0.0f32; 6];
        let mut m_len = 0usize;
        for k in 0..6 {
            let lon = spin + k as f32 * std::f32::consts::FRAC_PI_3;
            if lon.cos() > 0.0 {
                meridians[m_len] = lon.sin();
                m_len += 1;
            }
        }
        let meridians = &meridians[..m_len];

        let mut cached_px = Vec::with_capacity(((w * h) / 2).max(256) as usize);
        for ry in 0..h {
            let lfy = ry as f32 + 0.5;
            let v = lfy / hf;
            let top = (1.0 - v).powi(3) * 0.14;
            let dy = lfy - gy;
            let dy_sq = dy * dy;
            let chord = (gr * gr - dy_sq).max(0.0).sqrt();
            let check_corner = ry < top_corner_ly;
            let py = y + ry;
            let py_ok = py >= y0 && py < y1;
            let row_off = if py_ok { py as usize * CANVAS_W } else { 0 };
            for rx in 0..w {
                let lfx = rx as f32 + 0.5;
                let clip = if check_corner {
                    let c = (0.5 - rounded_box_sdf(lfx, lfy, 0.0, 0.0, wf, hf, tl, tr, 0.0, 0.0))
                        .clamp(0.0, 1.0);
                    if c <= 0.0 {
                        continue;
                    }
                    c
                } else {
                    1.0
                };
                let u = lfx / wf;
                let diag = u * 0.75 + v * 0.65 - 0.48;
                let sheen = if diag.abs() < 0.85 {
                    (-diag * diag * 6.5).exp() * 0.10
                } else {
                    0.0
                };
                let light = (top + sheen) * clip;
                let wa = if light > 0.01 {
                    (light * 255.0) as u8
                } else {
                    0
                };

                let dx = lfx - gx;
                let d_sq = dx * dx + dy_sq;
                let ba = if d_sq <= max_r_sq {
                    let d = d_sq.sqrt();
                    let mut dist = (d - gr).abs();
                    if d < gr {
                        dist = dist.min(dy.abs());
                        dist = dist.min((dy.abs() - gr * 0.5).abs());
                        for &s in meridians {
                            dist = dist.min((dx - s * chord).abs());
                        }
                    }
                    let cov = (half_stroke + 0.5 - dist).clamp(0.0, 1.0) * clip;
                    if cov > 0.0 {
                        (cov * 26.0) as u8
                    } else {
                        0
                    }
                } else {
                    0
                };

                if wa > 0 || ba > 0 {
                    if let (Ok(rx16), Ok(ry16)) = (u16::try_from(rx), u16::try_from(ry)) {
                        cached_px.push((rx16, ry16, wa, ba));
                    }
                    if py_ok {
                        let px = x + rx;
                        if px >= x0 && px < x1 {
                            let idx = row_off + px as usize;
                            if wa > 0 {
                                self.pixels[idx] = blend_premul(self.pixels[idx], 255, 255, 255, wa);
                            }
                            if ba > 0 {
                                self.pixels[idx] = blend_premul(self.pixels[idx], 0, 0, 0, ba);
                            }
                        }
                    }
                }
            }
        }
        self.glare_cache = Some(CachedGlare {
            key: gkey,
            pixels: cached_px,
        });
    }

    /// Sleek modern glowing emerald indicator for ON (`#10B981` + subtle halo) and clean muted ring for OFF.
    pub fn draw_modern_toggle(&mut self, cx: f32, cy: f32, on: bool, light_surface: bool) {
        if on {
            // Soft outer emerald glow halo
            let halo_a = if light_surface { 55 } else { 68 };
            self.fill_circle(cx, cy, 9.2, Rgba::new(16, 185, 129, halo_a));
            // Crisp emerald core (`#10B981` / `#00E676` blend)
            self.fill_circle(cx, cy, 5.6, Rgba::new(16, 208, 128, 255));
            // Subtle inner specular highlight
            self.fill_circle(cx - 1.2, cy - 1.3, 2.1, Rgba::new(167, 243, 208, 145));
        } else {
            // Muted hollow ring / recessed dot for OFF
            let fill = if light_surface {
                Rgba::new(203, 213, 225, 210)
            } else {
                Rgba::new(18, 26, 40, 220)
            };
            let rim = if light_surface {
                Rgba::new(100, 116, 139, 230)
            } else {
                Rgba::new(100, 116, 139, 175)
            };
            self.fill_circle(cx, cy, 5.4, rim);
            self.fill_circle(cx, cy, 3.8, fill);
        }
    }

    /// Blits a square `size x size` alpha-coverage mask tinted with `c` centered at `(cx, cy)`.
    pub fn blit_alpha_mask(&mut self, cx: i32, cy: i32, size: usize, mask: &[u8], c: Rgba) {
        if c.a == 0 || size == 0 || mask.len() < size * size {
            return;
        }
        let ox = cx - (size as i32) / 2;
        let oy = cy - (size as i32) / 2;
        self.mark_dirty(ox, oy, ox + size as i32, oy + size as i32);
        let ca = u32::from(c.a);
        for sy in 0..size {
            let py = oy + sy as i32;
            if py < 0 || py >= CANVAS_H as i32 {
                continue;
            }
            let row_off = sy * size;
            for sx in 0..size {
                let m = mask[row_off + sx];
                if m == 0 {
                    continue;
                }
                let px = ox + sx as i32;
                if px < 0 || px >= CANVAS_W as i32 {
                    continue;
                }
                let a = ((u32::from(m) * ca + 127) / 255) as u8;
                if a > 0 {
                    self.blend_px(px, py, c.r, c.g, c.b, a);
                }
            }
        }
    }
}

/// Exact Inigo Quilez SDF for a rounded rectangle with independent corner radii `(tl, tr, br, bl)`.
#[inline(always)]
fn rounded_box_sdf(
    px: f32,
    py: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    tl: f32,
    tr: f32,
    br: f32,
    bl: f32,
) -> f32 {
    let hx = w * 0.5;
    let hy = h * 0.5;
    let rx = px - (x + hx);
    let ry = py - (y + hy);
    let r = if rx < 0.0 {
        if ry < 0.0 { tl } else { bl }
    } else if ry < 0.0 {
        tr
    } else {
        br
    };
    let qx = rx.abs() - hx + r;
    let qy = ry.abs() - hy + r;
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

#[inline(always)]
fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    (f32::from(a) + (f32::from(b) - f32::from(a)) * t + 0.5).clamp(0.0, 255.0) as u8
}

#[inline(always)]
fn color_luma(c: Rgba) -> f32 {
    0.299 * f32::from(c.r) + 0.587 * f32::from(c.g) + 0.114 * f32::from(c.b)
}

#[inline(always)]
fn mix_rgba(a: Rgba, b: Rgba, t: f32, alpha: u8) -> Rgba {
    Rgba::new(
        lerp_u8(a.r, b.r, t),
        lerp_u8(a.g, b.g, t),
        lerp_u8(a.b, b.b, t),
        alpha,
    )
}

/// Derived Modern Revamp palette computed harmoniously from any of the 16 built-in themes.
#[derive(Clone, Copy, Debug)]
struct ModernPalette {
    head_top: Rgba,
    head_bot: Rgba,
    foot_top: Rgba,
    foot_bot: Rgba,
    foot_text: Rgba,
    body_bg: Rgba,
    border: Rgba,
    sel_bg: Rgba,
    sel_text: Rgba,
    sel_is_light: bool,
    row_text: Rgba,
    row_muted: Rgba,
    break_text: Rgba,
    break_line: Rgba,
}

fn derive_modern_palette(cfg: &super::config::MenyooConfig) -> ModernPalette {
    let tb = cfg.titlebox;
    let ac = cfg.accent;
    let tb_luma = color_luma(tb);
    let tb_is_dark = tb_luma < 28.0;
    let tb_is_white = tb.r > 235 && tb.g > 235 && tb.b > 235;

    // Pick signature glow color for outer border & subtle glass tint.
    let sig = if tb_is_dark || tb_is_white { ac } else { tb };
    let border = Rgba::new(sig.r, sig.g, sig.b, 185);

    // Header diagonal gradient (`hero.svg`: bright top-left -> slightly richer bottom-right).
    let (head_top, head_bot) = if tb_is_dark {
        (
            mix_rgba(Rgba::new(14, 20, 32, 248), ac, 0.14, 248),
            mix_rgba(Rgba::new(7, 11, 19, 248), ac, 0.06, 248),
        )
    } else if tb_is_white {
        (
            Rgba::new(252, 254, 255, 250),
            mix_rgba(Rgba::new(224, 232, 244, 250), ac, 0.08, 250),
        )
    } else {
        let lifted = mix_rgba(tb, Rgba::new(255, 255, 255, 255), 0.10, 248);
        let shaded = Rgba::new(
            (f32::from(tb.r) * 0.70) as u8,
            (f32::from(tb.g) * 0.70) as u8,
            (f32::from(tb.b) * 0.76) as u8,
            248,
        );
        let blended_bot = mix_rgba(shaded, ac, 0.18, 248);
        (lifted, blended_bot)
    };

    // Footer bar gradient & auto-contrasted crisp footer text.
    let foot_top = mix_rgba(head_top, head_bot, 0.25, 248);
    let foot_bot = head_bot;
    let foot_luma = 0.5 * (color_luma(foot_top) + color_luma(foot_bot));
    let foot_text = if tb_is_dark {
        Rgba::new(cfg.optioncount.r, cfg.optioncount.g, cfg.optioncount.b, 255)
    } else if foot_luma > 122.0 {
        Rgba::new(4, 16, 28, 255)
    } else {
        Rgba::new(245, 249, 255, 255)
    };

    // Deep midnight-glass body (~92% alpha), honoring colored theme backgrounds (e.g. Halloween).
    let bg_chroma = cfg.bg.r.max(cfg.bg.g).max(cfg.bg.b) - cfg.bg.r.min(cfg.bg.g).min(cfg.bg.b);
    let body_bg = if bg_chroma > 35 {
        mix_rgba(Rgba::new(8, 10, 18, 235), cfg.bg, 0.42, 235)
    } else {
        mix_rgba(Rgba::new(6, 10, 18, 235), sig, 0.05, 235)
    };

    // Selection pill: crisp #F1F5F9 on classic/white highlights, rich tinted pill on colored themes.
    let sel_luma = color_luma(cfg.selectionhi);
    let sel_chroma = cfg.selectionhi.r.max(cfg.selectionhi.g).max(cfg.selectionhi.b)
        - cfg.selectionhi.r.min(cfg.selectionhi.g).min(cfg.selectionhi.b);
    let sel_bg = if sel_chroma < 28 && sel_luma > 180.0 {
        Rgba::new(241, 245, 249, 248)
    } else {
        Rgba::new(
            cfg.selectionhi.r,
            cfg.selectionhi.g,
            cfg.selectionhi.b,
            cfg.selectionhi.a.max(232),
        )
    };
    let sel_is_light = color_luma(sel_bg) > 135.0;
    let sel_text = if sel_is_light {
        Rgba::new(7, 12, 22, 255)
    } else {
        Rgba::new(248, 250, 252, 255)
    };

    // Option text: preserve colored text themes (e.g. Black & Green/Red/Yellow), refine pure white to #E2E8F0.
    let opt_chroma = cfg.optiontext.r.max(cfg.optiontext.g).max(cfg.optiontext.b)
        - cfg.optiontext.r.min(cfg.optiontext.g).min(cfg.optiontext.b);
    let row_text = if opt_chroma < 20 && cfg.optiontext.r > 230 {
        Rgba::new(226, 232, 240, 248)
    } else {
        cfg.optiontext
    };
    let row_muted = mix_rgba(row_text, Rgba::new(100, 116, 139, 255), 0.42, 220);
    let break_text = mix_rgba(sig, Rgba::new(226, 232, 240, 255), 0.35, 225);
    let break_line = Rgba::new(sig.r, sig.g, sig.b, 64);

    ModernPalette {
        head_top,
        head_bot,
        foot_top,
        foot_bot,
        foot_text,
        body_bg,
        border,
        sel_bg,
        sel_text,
        sel_is_light,
        row_text,
        row_muted,
        break_text,
        break_line,
    }
}

/// Square raster dimension (`18x18`, `15px` optical glyph + `1.5px` AA margin) for Modern UI mini-icons.
const ICON_SZ: usize = 18;

/// Analytical vector PlayStation face-button glyph variants (rendered inside `draw_ps_button`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum PsGlyph {
    Cross,
    Circle,
    Square,
    Triangle,
}

/// Resolves whether the overlay should render PlayStation (PS5/PS4) controller glyphs
/// (`1` = forced Xbox, `2` = forced PlayStation, `0`/Auto = follow live `BRIDGE.pad_kind`).
#[inline]
fn state_use_playstation_glyphs(state: &MenyooState) -> bool {
    match state.cfg.controller_glyphs {
        1 => false,
        2 => true,
        _ => super::menu::BRIDGE
            .pad_kind
            .load(std::sync::atomic::Ordering::Relaxed)
            == 1,
    }
}

/// Built-in 100% original cleanroom vector/SDF icons for Modern Revamp mode.
/// Users can optionally drop custom monochrome/transparent PNG overrides at
/// `<stuff_dir>/icons/<slot>.png` without bundling any external assets in git or releases.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum MenuIcon {
    Player,
    Players,
    Vehicle,
    Weapon,
    Teleport,
    Wardrobe,
    Spooner,
    Weather,
    Time,
    Water,
    Zombie,
    Search,
    Settings,
    Vision,
    Anims,
    Stats,
    Missions,
    Plugins,
    Inventory,
    Garage,
    Cinema,
    Bookmark,
    Misc,
}

impl MenuIcon {
    #[cfg(test)]
    const ALL: [Self; 23] = [
        Self::Player,
        Self::Players,
        Self::Vehicle,
        Self::Weapon,
        Self::Teleport,
        Self::Wardrobe,
        Self::Spooner,
        Self::Weather,
        Self::Time,
        Self::Water,
        Self::Zombie,
        Self::Search,
        Self::Settings,
        Self::Vision,
        Self::Anims,
        Self::Stats,
        Self::Missions,
        Self::Plugins,
        Self::Inventory,
        Self::Garage,
        Self::Cinema,
        Self::Bookmark,
        Self::Misc,
    ];

    const fn slot_name(self) -> &'static str {
        match self {
            Self::Player => "player",
            Self::Players => "peds",
            Self::Vehicle => "vehicle",
            Self::Weapon => "weapons",
            Self::Teleport => "teleport",
            Self::Wardrobe => "wardrobe",
            Self::Spooner => "spooner",
            Self::Weather => "world",
            Self::Time => "time",
            Self::Water => "water",
            Self::Zombie => "zombie",
            Self::Search => "search",
            Self::Settings => "settings",
            Self::Vision => "vision",
            Self::Anims => "anims",
            Self::Stats => "stats",
            Self::Missions => "missions",
            Self::Plugins => "plugins",
            Self::Inventory => "inventory",
            Self::Garage => "garage",
            Self::Cinema => "cinema",
            Self::Bookmark => "bookmark",
            Self::Misc => "misc",
        }
    }
}

/// Maps a Modern Revamp menu row to its geometric icon (main menu categories,
/// submenu category links, and search prompts).
fn detect_menu_icon(item: &MenuItem, current_sub: SubmenuId) -> Option<MenuIcon> {
    if item.is_break {
        return None;
    }
    match item.action {
        Action::OpenSub(target) => Some(match target {
            SubmenuId::Players
            | SubmenuId::PedSpawner
            | SubmenuId::PlayAsAnimals
            | SubmenuId::CoopOnline => MenuIcon::Players,
            SubmenuId::PlayerOptions
            | SubmenuId::PlayerModelChanger
            | SubmenuId::PlayerBodyPhysique
            | SubmenuId::BodyMorphs
            | SubmenuId::PlayerProofs => MenuIcon::Player,
            SubmenuId::WardrobeOutfits
            | SubmenuId::SavedOutfits
            | SubmenuId::WardrobePartTransfer
            | SubmenuId::WardrobeItemsBrowser
            | SubmenuId::TattooStudio
            | SubmenuId::VipNightlifeHub
            | SubmenuId::CoopAvatar
            | SubmenuId::CoopAvatarOutfits
            | SubmenuId::CoopAvatarHair
            | SubmenuId::CoopAvatarNpc => MenuIcon::Wardrobe,
            SubmenuId::PlayerAnimations | SubmenuId::AnimationPlayer => MenuIcon::Anims,
            SubmenuId::SurvivalCores
            | SubmenuId::BodyProfiles
            | SubmenuId::LiveStatsBrowser
            | SubmenuId::CashEditor
            | SubmenuId::HudOptions
            | SubmenuId::MemoryScanner
            | SubmenuId::RvaInspector => MenuIcon::Stats,
            SubmenuId::PlayerControls => MenuIcon::Cinema,
            SubmenuId::VisionHax | SubmenuId::StudioPresets => MenuIcon::Vision,
            SubmenuId::VehicleOptions
            | SubmenuId::VehicleTechSystems
            | SubmenuId::VehicleSpawner
            | SubmenuId::VehicleCustoms
            | SubmenuId::VehicleTuningIds
            | SubmenuId::VehicleExtras
            | SubmenuId::VehicleDoors => MenuIcon::Vehicle,
            SubmenuId::SavedVehicles | SubmenuId::VehicleLscMods => MenuIcon::Garage,
            SubmenuId::TeleportOptions
            | SubmenuId::WaypointManager
            | SubmenuId::WaypointLandmarks
            | SubmenuId::WaypointFavourites
            | SubmenuId::TeleportMetro
            | SubmenuId::TeleportCustomCoords => MenuIcon::Teleport,
            SubmenuId::TeleportFavourites | SubmenuId::TeleportBookmarks => MenuIcon::Bookmark,
            SubmenuId::WeaponOptions
            | SubmenuId::WeaponAttachments
            | SubmenuId::WeaponFunMods
            | SubmenuId::NpcWeaponAssign
            | SubmenuId::GravityGun
            | SubmenuId::VehicleLaunchGun => MenuIcon::Weapon,
            SubmenuId::WeatherLighting | SubmenuId::WeatherTint => MenuIcon::Weather,
            SubmenuId::TimeOptions => MenuIcon::Time,
            SubmenuId::ObjectSpooner
            | SubmenuId::SpoonerDatabase
            | SubmenuId::SpoonerScenes
            | SubmenuId::SpoonerMaps
            | SubmenuId::SpoonerSettings => MenuIcon::Spooner,
            SubmenuId::WaterSeaLevel => MenuIcon::Water,
            SubmenuId::ZombieApocalypse => MenuIcon::Zombie,
            SubmenuId::MissionLauncher => MenuIcon::Missions,
            SubmenuId::Plugins | SubmenuId::PluginCustom(_) | SubmenuId::Scripts => {
                MenuIcon::Plugins
            }
            SubmenuId::InventoryItems => MenuIcon::Inventory,
            SubmenuId::MiscOptions
            | SubmenuId::EngineTools
            | SubmenuId::ChaosRandomizer
            | SubmenuId::Rainbomizer => MenuIcon::Misc,
            SubmenuId::Settings
            | SubmenuId::SettingsThemes
            | SubmenuId::SettingsColours
            | SubmenuId::SettingsColourEdit(_)
            | SubmenuId::SettingsFonts
            | SubmenuId::SettingsFontEdit(_)
            | SubmenuId::SettingsMenuPos
            | SubmenuId::SettingsSound
            | SubmenuId::SettingsFreeCamBinds => MenuIcon::Settings,
            SubmenuId::MainMenu => MenuIcon::Misc,
        }),
        Action::OpenTextPrompt(
            TextPromptKind::VehicleSearch
            | TextPromptKind::WeaponSearch
            | TextPromptKind::PropSearch
            | TextPromptKind::PedSearch
            | TextPromptKind::OutfitSearch
            | TextPromptKind::SkinSearch
            | TextPromptKind::LiveStatSearch
            | TextPromptKind::MissionSearch
            | TextPromptKind::TattooSearch
            | TextPromptKind::InventorySearch,
        ) => Some(MenuIcon::Search),
        _ => {
            let low = item.label.to_ascii_lowercase();
            if low.starts_with("search ") || low.contains("search...") {
                Some(MenuIcon::Search)
            } else if low.contains("inventory") || low.contains("consumable") || low.contains("tonic") {
                Some(MenuIcon::Inventory)
            } else if low.contains("garage") || low.contains("saved vehicle") {
                Some(MenuIcon::Garage)
            } else if low.contains("cinema") || low.contains("dolly") || low.contains("photo studio") {
                Some(MenuIcon::Cinema)
            } else if low.contains("bookmark") || low.contains("atlas") {
                Some(MenuIcon::Bookmark)
            } else if low.contains("mission") {
                Some(MenuIcon::Missions)
            } else if current_sub == SubmenuId::MainMenu {
                Some(MenuIcon::Misc)
            } else {
                None
            }
        }
    }
}

#[inline(always)]
fn sd_circle(x: f32, y: f32, cx: f32, cy: f32, r: f32) -> f32 {
    (x - cx).hypot(y - cy) - r
}

#[inline(always)]
fn sd_ring(x: f32, y: f32, cx: f32, cy: f32, r: f32, half_t: f32) -> f32 {
    ((x - cx).hypot(y - cy) - r).abs() - half_t
}

#[inline(always)]
fn sd_seg(x: f32, y: f32, ax: f32, ay: f32, bx: f32, by: f32, r: f32) -> f32 {
    let pax = x - ax;
    let pay = y - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let h = ((pax * bax + pay * bay) / (bax * bax + bay * bay).max(1e-5)).clamp(0.0, 1.0);
    (pax - bax * h).hypot(pay - bay * h) - r
}

#[inline(always)]
fn sd_round_box(x: f32, y: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (x - cx).abs() - hx + r;
    let qy = (y - cy).abs() - hy + r;
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

#[inline(always)]
fn sd_ellipse(x: f32, y: f32, cx: f32, cy: f32, rx: f32, ry: f32) -> f32 {
    (((x - cx) / rx).hypot((y - cy) / ry) - 1.0) * rx.min(ry)
}

#[inline(always)]
fn sd_tri(x: f32, y: f32, a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
    let e0 = (b.0 - a.0, b.1 - a.1);
    let e1 = (c.0 - b.0, c.1 - b.1);
    let e2 = (a.0 - c.0, a.1 - c.1);
    let v0 = (x - a.0, y - a.1);
    let v1 = (x - b.0, y - b.1);
    let v2 = (x - c.0, y - c.1);
    let p = |v: (f32, f32), e: (f32, f32)| -> f32 {
        let t = ((v.0 * e.0 + v.1 * e.1) / (e.0 * e.0 + e.1 * e.1).max(1e-5)).clamp(0.0, 1.0);
        let dx = v.0 - e.0 * t;
        let dy = v.1 - e.1 * t;
        dx * dx + dy * dy
    };
    let s = (e0.0 * e2.1 - e0.1 * e2.0).signum();
    let d0 = p(v0, e0);
    let d1 = p(v1, e1);
    let d2 = p(v2, e2);
    let c0 = s * (v0.0 * e0.1 - v0.1 * e0.0);
    let c1 = s * (v1.0 * e1.1 - v1.1 * e1.0);
    let c2 = s * (v2.0 * e2.1 - v2.1 * e2.0);
    let dist = d0.min(d1).min(d2).sqrt();
    if c0 >= 0.0 && c1 >= 0.0 && c2 >= 0.0 {
        -dist
    } else {
        dist
    }
}

/// Evaluates the signed distance (pixels; `< 0` inside) for our built-in geometric icon at `(x, y)`.
fn eval_icon_sdf(icon: MenuIcon, x: f32, y: f32) -> f32 {
    match icon {
        MenuIcon::Player => {
            let head = sd_circle(x, y, 0.0, -3.5, 2.45);
            let body = sd_ellipse(x, y, 0.0, 4.9, 5.2, 4.4).max(y - 5.9);
            head.min(body)
        }
        MenuIcon::Players => {
            let h1 = sd_circle(x, y, -1.5, -3.1, 2.05);
            let b1 = sd_ellipse(x, y, -1.5, 4.8, 4.1, 3.7).max(y - 5.9);
            let front = h1.min(b1);
            let h2 = sd_circle(x, y, 3.2, -2.3, 1.65);
            let b2 = sd_ellipse(x, y, 3.3, 4.7, 3.1, 3.0).max(y - 5.6);
            let back = h2.min(b2).max(-(front - 0.85));
            front.min(back)
        }
        MenuIcon::Vehicle => {
            let lower = sd_round_box(x, y, 0.0, 1.25, 6.2, 1.65, 1.0);
            let cabin = sd_round_box(x, y, -0.35, -1.3, 3.55, 1.65, 1.35);
            let win = sd_round_box(x, y, -0.35, -1.1, 2.25, 0.85, 0.55);
            let arch_l = sd_circle(x, y, -3.5, 3.15, 2.15);
            let arch_r = sd_circle(x, y, 3.5, 3.15, 2.15);
            let shell = lower.min(cabin).max(-win).max(-arch_l).max(-arch_r);
            let wl = sd_ring(x, y, -3.5, 3.15, 1.25, 0.65);
            let wr = sd_ring(x, y, 3.5, 3.15, 1.25, 0.65);
            shell.min(wl).min(wr)
        }
        MenuIcon::Weapon => {
            let ring = sd_ring(x, y, 0.0, 0.0, 4.25, 0.72);
            let t0 = sd_seg(x, y, 0.0, -6.5, 0.0, -2.55, 0.72);
            let t1 = sd_seg(x, y, 0.0, 2.55, 0.0, 6.5, 0.72);
            let t2 = sd_seg(x, y, -6.5, 0.0, -2.55, 0.0, 0.72);
            let t3 = sd_seg(x, y, 2.55, 0.0, 6.5, 0.0, 0.72);
            let dot = sd_circle(x, y, 0.0, 0.0, 1.05);
            ring.min(t0).min(t1).min(t2).min(t3).min(dot)
        }
        MenuIcon::Teleport => {
            let head = sd_circle(x, y, 0.0, -1.85, 4.35);
            let tip = sd_tri(x, y, (-3.85, -0.25), (3.85, -0.25), (0.0, 6.35)) - 0.3;
            let hole = sd_circle(x, y, 0.0, -1.85, 1.75);
            head.min(tip).max(-hole)
        }
        MenuIcon::Wardrobe => {
            let hook_ring = sd_ring(x, y, 0.0, -4.0, 1.55, 0.70);
            let hook_open = hook_ring.max(if x < -0.25 && y > -3.55 { 2.0 } else { -10.0 });
            let stem = sd_seg(x, y, 0.0, -2.45, 0.0, -1.0, 0.70);
            let sl = sd_seg(x, y, 0.0, -1.1, -6.0, 3.6, 0.74);
            let sr = sd_seg(x, y, 0.0, -1.1, 6.0, 3.6, 0.74);
            let sb = sd_seg(x, y, -6.0, 3.6, 6.0, 3.6, 0.74);
            hook_open.min(stem).min(sl).min(sr).min(sb)
        }
        MenuIcon::Spooner => {
            let top = (0.0, -6.15);
            let tr = (5.35, -3.05);
            let br = (5.35, 3.05);
            let bot = (0.0, 6.15);
            let bl = (-5.35, 3.05);
            let tl = (-5.35, -3.05);
            let c = (0.0, 0.0);
            let r = 0.68;
            let mut d = sd_seg(x, y, top.0, top.1, tr.0, tr.1, r);
            for (a, b) in [
                (tr, br),
                (br, bot),
                (bot, bl),
                (bl, tl),
                (tl, top),
                (c, tl),
                (c, tr),
                (c, bot),
            ] {
                d = d.min(sd_seg(x, y, a.0, a.1, b.0, b.1, r));
            }
            d
        }
        MenuIcon::Weather => {
            let mut d = sd_circle(x, y, 0.0, 0.0, 2.75);
            for k in 0..8 {
                let ang = (k as f32) * std::f32::consts::FRAC_PI_4;
                let (s, c) = ang.sin_cos();
                d = d.min(sd_seg(x, y, c * 4.45, s * 4.45, c * 6.3, s * 6.3, 0.68));
            }
            d
        }
        MenuIcon::Time => {
            let rim = sd_ring(x, y, 0.0, 0.0, 5.55, 0.76);
            let hub = sd_circle(x, y, 0.0, 0.0, 0.85);
            let min_h = sd_seg(x, y, 0.0, 0.0, 0.0, -3.4, 0.70);
            let hr_h = sd_seg(x, y, 0.0, 0.0, 2.75, 1.5, 0.70);
            rim.min(hub).min(min_h).min(hr_h)
        }
        MenuIcon::Water => {
            let mut d = 100.0f32;
            let pts: [(f32, f32); 7] = [
                (-6.0, 0.4),
                (-4.0, -1.2),
                (-2.0, 0.4),
                (0.0, 1.3),
                (2.0, 0.4),
                (4.0, -1.2),
                (6.0, 0.4),
            ];
            for row_y in [-2.3f32, 2.3f32] {
                for w in pts.windows(2) {
                    d = d.min(sd_seg(
                        x,
                        y,
                        w[0].0,
                        w[0].1 + row_y,
                        w[1].0,
                        w[1].1 + row_y,
                        0.80,
                    ));
                }
            }
            d
        }
        MenuIcon::Zombie => {
            let cran = sd_circle(x, y, 0.0, -1.4, 4.75);
            let jaw = sd_round_box(x, y, 0.0, 3.65, 2.75, 1.85, 0.85);
            let eye_l = sd_circle(x, y, -1.9, -0.8, 1.32);
            let eye_r = sd_circle(x, y, 1.9, -0.8, 1.32);
            let nose = sd_circle(x, y, 0.0, 1.35, 0.70);
            let t0 = sd_seg(x, y, -0.95, 3.85, -0.95, 5.9, 0.40);
            let t1 = sd_seg(x, y, 0.95, 3.85, 0.95, 5.9, 0.40);
            cran.min(jaw)
                .max(-eye_l)
                .max(-eye_r)
                .max(-nose)
                .max(-t0)
                .max(-t1)
        }
        MenuIcon::Search => {
            let lens = sd_ring(x, y, -1.35, -1.35, 3.75, 0.82);
            let handle = sd_seg(x, y, 1.55, 1.55, 5.65, 5.65, 0.98);
            lens.min(handle)
        }
        MenuIcon::Settings => {
            let mut d = sd_circle(x, y, 0.0, 0.0, 4.15);
            for k in 0..8 {
                let ang = (k as f32) * std::f32::consts::FRAC_PI_4;
                let (s, c) = ang.sin_cos();
                d = d.min(sd_seg(x, y, c * 3.4, s * 3.4, c * 5.45, s * 5.45, 1.05));
            }
            d.max(-sd_circle(x, y, 0.0, 0.0, 2.0))
        }
        MenuIcon::Vision => {
            let top_c = sd_circle(x, y, 0.0, 5.6, 8.5);
            let bot_c = sd_circle(x, y, 0.0, -5.6, 8.5);
            let outline = top_c.max(bot_c).abs() - 0.76;
            let pupil = sd_circle(x, y, 0.0, 0.0, 2.05);
            outline.min(pupil)
        }
        MenuIcon::Anims => {
            let head = sd_circle(x, y, 1.55, -4.6, 1.5);
            let torso = sd_seg(x, y, 1.0, -2.4, -0.5, 1.35, 0.88);
            let arm_f = sd_seg(x, y, 0.8, -1.55, 4.3, -0.35, 0.70);
            let arm_b = sd_seg(x, y, 0.6, -1.55, -3.5, -0.35, 0.70);
            let leg_f = sd_seg(x, y, -0.4, 1.35, 3.65, 5.45, 0.76);
            let leg_b = sd_seg(x, y, -0.5, 1.35, -4.25, 5.05, 0.76);
            head.min(torso).min(arm_f).min(arm_b).min(leg_f).min(leg_b)
        }
        MenuIcon::Stats => {
            let b0 = sd_round_box(x, y, -4.15, 2.55, 1.22, 2.75, 0.55);
            let b1 = sd_round_box(x, y, 0.0, -0.15, 1.22, 5.45, 0.55);
            let b2 = sd_round_box(x, y, 4.15, 1.15, 1.22, 4.15, 0.55);
            b0.min(b1).min(b2)
        }
        MenuIcon::Missions => {
            let mut d = 100.0f32;
            let r_out = 6.2f32;
            let r_in = 2.55f32;
            for k in 0..5 {
                let a0 = -std::f32::consts::FRAC_PI_2 + (k as f32) * std::f32::consts::TAU / 5.0;
                let a1 = a0 + std::f32::consts::TAU / 10.0;
                let a2 = a0 - std::f32::consts::TAU / 10.0;
                let tip = (a0.cos() * r_out, a0.sin() * r_out);
                let r_pt = (a1.cos() * r_in, a1.sin() * r_in);
                let l_pt = (a2.cos() * r_in, a2.sin() * r_in);
                d = d.min(sd_tri(x, y, (0.0, 0.0), l_pt, tip));
                d = d.min(sd_tri(x, y, (0.0, 0.0), tip, r_pt));
            }
            d
        }
        MenuIcon::Plugins => {
            let p_l = sd_seg(x, y, -2.1, -5.6, -2.1, -2.1, 0.72);
            let p_r = sd_seg(x, y, 2.1, -5.6, 2.1, -2.1, 0.72);
            let body = sd_round_box(x, y, 0.0, -0.1, 3.65, 2.35, 1.15);
            let cord = sd_seg(x, y, 0.0, 2.2, 0.0, 5.7, 0.85);
            p_l.min(p_r).min(body).min(cord)
        }
        MenuIcon::Inventory => {
            // Crisp cleanroom supply satchel / pack with top handle, flap crease, and clasp.
            let body = sd_round_box(x, y, 0.0, 1.15, 5.1, 4.15, 1.25);
            let handle_out = sd_round_box(x, y, 0.0, -3.55, 2.55, 1.55, 0.95);
            let handle_in = sd_round_box(x, y, 0.0, -3.25, 1.35, 0.95, 0.45);
            let handle = handle_out.max(-handle_in);
            let seam = sd_seg(x, y, -4.6, -0.35, 4.6, -0.35, 0.42);
            let buckle = sd_round_box(x, y, 0.0, -0.15, 1.15, 1.05, 0.35);
            body.min(handle).max(-seam).min(buckle)
        }
        MenuIcon::Garage => {
            // Clean gable roofline + garage frame + horizontal roller door slats.
            let roof_l = sd_seg(x, y, -6.1, -1.1, 0.0, -5.6, 0.92);
            let roof_r = sd_seg(x, y, 0.0, -5.6, 6.1, -1.1, 0.92);
            let walls = sd_round_box(x, y, 0.0, 2.15, 4.75, 3.45, 0.65);
            let bay = sd_round_box(x, y, 0.0, 2.65, 3.25, 2.75, 0.35);
            let slat1 = sd_seg(x, y, -2.75, 1.35, 2.75, 1.35, 0.46);
            let slat2 = sd_seg(x, y, -2.75, 3.15, 2.75, 3.15, 0.46);
            let slat3 = sd_seg(x, y, -2.75, 4.85, 2.75, 4.85, 0.46);
            roof_l
                .min(roof_r)
                .min(walls.max(-bay))
                .min(slat1)
                .min(slat2)
                .min(slat3)
        }
        MenuIcon::Cinema => {
            // Classic twin-reel cinema camera body + forward lens cone.
            let reel_l = sd_ring(x, y, -2.7, -3.3, 1.85, 0.68);
            let reel_r = sd_ring(x, y, 1.3, -3.3, 1.85, 0.68);
            let body = sd_round_box(x, y, -0.8, 1.65, 3.95, 2.85, 0.85);
            let lens = sd_tri(x, y, (2.6, 1.65), (6.1, -0.7), (6.1, 4.0));
            reel_l.min(reel_r).min(body).min(lens)
        }
        MenuIcon::Bookmark => {
            // Crisp vertical ribbon bookmark with clean bottom chevron cutout.
            let body = sd_round_box(x, y, 0.0, -0.2, 3.85, 5.45, 0.95);
            let notch = sd_tri(x, y, (0.0, 1.75), (-4.1, 6.1), (4.1, 6.1));
            body.max(-notch)
        }
        MenuIcon::Misc => {
            let l0 = sd_seg(x, y, -5.6, -4.0, 5.6, -4.0, 0.58);
            let l1 = sd_seg(x, y, -5.6, 0.0, 5.6, 0.0, 0.58);
            let l2 = sd_seg(x, y, -5.6, 4.0, 5.6, 4.0, 0.58);
            let k0 = sd_circle(x, y, -2.2, -4.0, 1.45);
            let k1 = sd_circle(x, y, 2.4, 0.0, 1.45);
            let k2 = sd_circle(x, y, -0.9, 4.0, 1.45);
            l0.min(l1).min(l2).min(k0).min(k1).min(k2)
        }
    }
}

/// Rasterizes a built-in geometric icon into a crisp `18x18` analytical-SDF alpha mask.
fn render_sdf_icon(icon: MenuIcon) -> [u8; ICON_SZ * ICON_SZ] {
    let mut mask = [0u8; ICON_SZ * ICON_SZ];
    let half = (ICON_SZ as f32) * 0.5;
    for py in 0..ICON_SZ {
        let y = py as f32 + 0.5 - half;
        for px in 0..ICON_SZ {
            let x = px as f32 + 0.5 - half;
            let d = eval_icon_sdf(icon, x, y);
            let cov = (0.55 - d).clamp(0.0, 1.0);
            mask[py * ICON_SZ + px] = (cov * 255.0 + 0.5) as u8;
        }
    }
    mask
}

/// Decodes an optional user-provided 8-bit PNG icon (`<stuff_dir>/icons/<slot>.png`)
/// into a bilinearly downsampled `18x18` alpha mask (`1px` AA margin around `16x16` glyph).
fn load_user_icon_png(path: &Path) -> Option<[u8; ICON_SZ * ICON_SZ]> {
    let data = std::fs::read(path).ok()?;
    if data.len() < 33 || &data[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut pos = 8usize;
    let mut src_w = 0usize;
    let mut src_h = 0usize;
    let mut bit_depth = 0u8;
    let mut color_type = 0u8;
    let mut idat = Vec::new();
    while pos + 12 <= data.len() {
        let len = u32::from_be_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
        let kind = &data[pos + 4..pos + 8];
        let payload_start = pos + 8;
        let payload_end = payload_start.checked_add(len)?;
        if payload_end + 4 > data.len() {
            break;
        }
        let payload = &data[payload_start..payload_end];
        match kind {
            b"IHDR" if payload.len() >= 13 => {
                src_w = u32::from_be_bytes(payload[0..4].try_into().ok()?) as usize;
                src_h = u32::from_be_bytes(payload[4..8].try_into().ok()?) as usize;
                bit_depth = payload[8];
                color_type = payload[9];
            }
            b"IDAT" => idat.extend_from_slice(payload),
            b"IEND" => break,
            _ => {}
        }
        pos = payload_end + 4;
    }
    let bpp = match color_type {
        0 => 1usize, // Gray
        2 => 3usize, // RGB
        4 => 2usize, // GrayA
        6 => 4usize, // RGBA
        _ => return None,
    };
    if src_w == 0 || src_h == 0 || src_w > 1024 || src_h > 1024 || bit_depth != 8 {
        return None;
    }
    let stride = src_w.checked_mul(bpp)?;
    let expected = (stride + 1).checked_mul(src_h)?;
    let mut raw = vec![0u8; expected];
    let mut inflate = zlib_rs::Inflate::new(true, 15);
    let mut in_pos = 0usize;
    let mut out_pos = 0usize;
    loop {
        match inflate.decompress(
            &idat[in_pos..],
            &mut raw[out_pos..],
            zlib_rs::InflateFlush::NoFlush,
        ) {
            Ok(zlib_rs::Status::StreamEnd) => {
                out_pos = inflate.total_out() as usize;
                break;
            }
            Ok(zlib_rs::Status::Ok) => {
                let ni = inflate.total_in() as usize;
                let no = inflate.total_out() as usize;
                if ni == in_pos && no == out_pos {
                    return None;
                }
                in_pos = ni;
                out_pos = no;
            }
            _ => return None,
        }
    }
    if out_pos < expected {
        return None;
    }

    let mut pixels = vec![0u8; src_h * stride];
    for y in 0..src_h {
        let f = raw[y * (stride + 1)];
        let src_row = &raw[y * (stride + 1) + 1..(y + 1) * (stride + 1)];
        let row_off = y * stride;
        for i in 0..stride {
            let x = src_row[i];
            let a = if i >= bpp { pixels[row_off + i - bpp] } else { 0 };
            let b = if y > 0 { pixels[row_off - stride + i] } else { 0 };
            let c = if y > 0 && i >= bpp {
                pixels[row_off - stride + i - bpp]
            } else {
                0
            };
            let recon = match f {
                0 => x,
                1 => x.wrapping_add(a),
                2 => x.wrapping_add(b),
                3 => x.wrapping_add(((u16::from(a) + u16::from(b)) / 2) as u8),
                4 => {
                    let p = i32::from(a) + i32::from(b) - i32::from(c);
                    let pa = (p - i32::from(a)).abs();
                    let pb = (p - i32::from(b)).abs();
                    let pc = (p - i32::from(c)).abs();
                    let pr = if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    };
                    x.wrapping_add(pr)
                }
                _ => return None,
            };
            pixels[row_off + i] = recon;
        }
    }

    // Extract single-channel coverage (alpha if transparent PNG, else luminance).
    let has_alpha_var = (color_type == 4 || color_type == 6)
        && (0..src_w * src_h).any(|i| pixels[i * bpp + (bpp - 1)] < 250);
    let mut src_mask = vec![0u8; src_w * src_h];
    for i in 0..src_w * src_h {
        let off = i * bpp;
        src_mask[i] = if has_alpha_var {
            pixels[off + (bpp - 1)]
        } else if color_type == 0 || color_type == 4 {
            pixels[off]
        } else {
            ((u32::from(pixels[off]) * 77
                + u32::from(pixels[off + 1]) * 150
                + u32::from(pixels[off + 2]) * 29)
                >> 8) as u8
        };
    }

    // Bilinearly downsample into inner 16x16 box of the 18x18 icon mask.
    let mut out = [0u8; ICON_SZ * ICON_SZ];
    let inner = ICON_SZ - 2;
    let sx_scale = src_w as f32 / inner as f32;
    let sy_scale = src_h as f32 / inner as f32;
    for y in 0..inner {
        let fy = (y as f32 + 0.5) * sy_scale - 0.5;
        let y0 = (fy.floor() as isize).clamp(0, src_h as isize - 1) as usize;
        let y1 = (y0 + 1).min(src_h - 1);
        let wy = (fy - fy.floor()).clamp(0.0, 1.0);
        for x in 0..inner {
            let fx = (x as f32 + 0.5) * sx_scale - 0.5;
            let x0 = (fx.floor() as isize).clamp(0, src_w as isize - 1) as usize;
            let x1 = (x0 + 1).min(src_w - 1);
            let wx = (fx - fx.floor()).clamp(0.0, 1.0);
            let m00 = f32::from(src_mask[y0 * src_w + x0]);
            let m10 = f32::from(src_mask[y0 * src_w + x1]);
            let m01 = f32::from(src_mask[y1 * src_w + x0]);
            let m11 = f32::from(src_mask[y1 * src_w + x1]);
            let top = m00 + (m10 - m00) * wx;
            let bot = m01 + (m11 - m01) * wx;
            out[(y + 1) * ICON_SZ + (x + 1)] = (top + (bot - top) * wy + 0.5).clamp(0.0, 255.0) as u8;
        }
    }
    Some(out)
}

/// Lazily caches 18x18 alpha masks: checks optional `<stuff_dir>/icons/<slot>.png` once
/// per slot and falls back to the 100% built-in cleanroom SDF vector glyphs (zero per-frame I/O).
#[derive(Default)]
struct IconPackCache {
    masks: HashMap<MenuIcon, [u8; ICON_SZ * ICON_SZ]>,
}

impl IconPackCache {
    fn clear(&mut self) {
        self.masks.clear();
    }

    fn resolve(&mut self, stuff_dir: &Path, icon: MenuIcon) -> &[u8; ICON_SZ * ICON_SZ] {
        self.masks.entry(icon).or_insert_with(|| {
            let custom = stuff_dir
                .join("icons")
                .join(format!("{}.png", icon.slot_name()));
            if custom.is_file()
                && let Some(mask) = load_user_icon_png(&custom)
            {
                return mask;
            }
            render_sdf_icon(icon)
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ModernCardCacheKey {
    menu_x: i32,
    header_y: i32,
    menu_w: i32,
    card_h: i32,
    banner_h: i32,
    footer_h: i32,
    gradients: bool,
    body_bg: Rgba,
    head_top: Rgba,
    head_bot: Rgba,
    foot_top: Rgba,
    foot_bot: Rgba,
    border: Rgba,
}

struct CachedModernCard {
    key: ModernCardCacheKey,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
    pixels: Vec<u32>,
}

pub struct MenyooRenderer {
    pub canvas: Canvas,
    text: TextRasterizer,
    previews: PreviewCache,
    icons: IconPackCache,
    modern_card_cache: Option<CachedModernCard>,
    /// EzsMenu window chrome cache `(x0, y0, w, h, pixels)`.
    ezs_chrome_cache: Option<(usize, usize, usize, usize, Vec<u32>)>,
    prev_dirty_rect: Option<[usize; 4]>,
    last_upload_rect: Option<[usize; 4]>,
    #[cfg(test)]
    suppress_external_hud_overlays: bool,
}

impl MenyooRenderer {
    pub fn new() -> Self {
        // Must run before the first font is created (fonts are cached per size).
        register_private_fonts(&super::config::resolve_stuff_dir());
        Self {
            canvas: Canvas::new(),
            text: TextRasterizer::new(),
            previews: PreviewCache::default(),
            icons: IconPackCache::default(),
            modern_card_cache: None,
            ezs_chrome_cache: None,
            prev_dirty_rect: None,
            last_upload_rect: None,
            #[cfg(test)]
            suppress_external_hud_overlays: false,
        }
    }

    pub fn clear_preview_cache(&mut self) {
        self.previews.clear();
        self.icons.clear();
        self.text.clear_cache();
        self.canvas.shadow_cache.clear();
        self.canvas.glare_cache = None;
        self.modern_card_cache = None;
        self.ezs_chrome_cache = None;
    }

    /// Bounding rectangle `[x0, y0, x1, y1]` (half-open pixels) covering every pixel
    /// modified by the most recent `render()` call (`union(prev_dirty_rect, curr_dirty_rect)`),
    /// for tight D3D12 partial `CopyTextureRegion` uploads in `gpu::record_overlay_rect`.
    pub fn last_upload_rect(&self) -> Option<[usize; 4]> {
        self.last_upload_rect
    }

    /// Renders the complete Menyoo PC (Revamped for GTA) frame into `self.canvas`.
    pub fn render(&mut self, state: &MenyooState) {
        if super::gpu::take_preview_cache_stale() {
            self.previews.clear();
            self.icons.clear();
        }
        let prev_rect = self.prev_dirty_rect;
        if let Some(r) = prev_rect {
            self.canvas.clear_rect(r);
        }
        self.canvas.dirty_rect = None;
        let now = Instant::now();
        let phase = now.duration_since(state.start_time).as_secs_f32();

        // Note: Vision Hax & Color Grading run as a true fullscreen HLSL pixel shader
        // (`over::record_postfx`) on the live game texture — zero CPU tint rectangle needed!

        // 1. Live Cinematic 2.39:1 letterbox bars.
        if state.cfg.cinematic_bars {
            let bar_h = 128;
            self.canvas.fill_rect(0, 0, CANVAS_W as i32, bar_h, Rgba::new(0, 0, 0, 255));
            self.canvas.fill_rect(0, CANVAS_H as i32 - bar_h, CANVAS_W as i32, bar_h, Rgba::new(0, 0, 0, 255));
        }

        // 3. Live Custom Crosshair reticle.
        if state.cfg.crosshair_style != 0 {
            self.draw_crosshair(state.cfg.crosshair_style, state.cfg.accent);
        }

        // 3. Live Top-Right HUD overlays (Menyoo FPS Counter, Telemetry Bar, Clock, Analogue Watch).
        self.draw_top_right_hud(state);

        // 3b. Live Top-Center Compass Heading Strip.
        if state.cfg.display_compass {
            self.draw_compass(state);
        }

        // 3c. Live Bottom-Right Classic Menyoo Digital Speedometer (MPH / KPH).
        if state.cfg.display_speedo {
            self.draw_speedometer(state);
        }

        // 4. Main Menyoo Menu panel (exact MAFINS `Menu.cpp` geometry!).
        // Build the submenu item list ONCE per frame and share it with `draw_instructional_buttons`
        // (cuts open-menu `Vec<MenuItem>` + `String` heap allocations in half!).
        if state.is_open {
            let menu_items = state.build_items();
            if crate::menu::ONLINE_ONLY {
                self.draw_ezs_window(state, &menu_items);
            } else {
                self.draw_menu_panel(state, &menu_items, phase, now);
                if state.cfg.show_instructional {
                    self.draw_instructional_buttons(state, &menu_items);
                }
            }
        }

        // 4b. Optional hilarious Session Status Counter badge!
        if state.cfg.uptime_badge {
            self.draw_uptime_badge(state, phase);
        }

        // 4c. Live Object Spooner HUD Card when Spooner Mode is active!
        if state.spooner_mode && state.spooner_box {
            self.draw_spooner_hud(state);
        }

        #[cfg(test)]
        let allow_ext = !self.suppress_external_hud_overlays;
        #[cfg(not(test))]
        let allow_ext = true;

        // 4d. Plugin SDK v2 custom 2D HUD overlay queue (0.00 ms atomic bypass when empty!).
        if allow_ext && super::plugins::has_plugin_draw_cmds() {
            self.draw_plugin_overlay_cmds();
        }

        // 4e. Experimental IPv6/UDP P2P Co-Op floating 3D peer nametag pills (0.00 ms when idle).
        if allow_ext && super::coop::should_draw_nametags() {
            self.draw_coop_nametags(&state.cfg);
        }

        // 5. In-Menu Keyboard Search / Text Input Modal (on top of menu!).
        if let Some(ref prompt) = state.text_prompt {
            self.draw_text_prompt(prompt, &state.cfg, &state.stuff_dir, phase);
        }

        // 6. Classic GTA Bottom-Left Feed Notifications (`PrintBottomLeft`).
        if !state.toasts.is_empty() {
            self.draw_toasts(state, now);
        }

        let curr_rect = self.canvas.dirty_rect;
        self.last_upload_rect = union_rects(prev_rect, curr_rect);
        self.prev_dirty_rect = curr_rect;
    }

    /// Static EzsMenu window chrome (shadow, body, tab strip, toolbar, status bar, help card),
    /// rasterised once and then blitted (~0.3 ms) on every redraw.
    fn draw_ezs_chrome(&mut self) {
        use crate::menu::{
            EZS_HELP_W, EZS_HELP_X, EZS_LIST_ROWS, EZS_LIST_Y, EZS_ROW_H, EZS_STATUS_H, EZS_TABBAR_H,
            EZS_TOOLBAR_H, EZS_WIN_H, EZS_WIN_W, EZS_WIN_X, EZS_WIN_Y,
        };
        let pad = 34i32;
        let x0 = (EZS_WIN_X - pad).clamp(0, CANVAS_W as i32) as usize;
        let y0 = (EZS_WIN_Y - pad).clamp(0, CANVAS_H as i32) as usize;
        let x1 = (EZS_WIN_X + EZS_WIN_W + pad).clamp(0, CANVAS_W as i32) as usize;
        let y1 = (EZS_WIN_Y + EZS_WIN_H + pad + 14).clamp(0, CANVAS_H as i32) as usize;
        if let Some((cx0, cy0, cw, ch, ref px)) = self.ezs_chrome_cache
            && cx0 == x0
            && cy0 == y0
            && cw == x1 - x0
            && ch == y1 - y0
        {
            self.canvas.mark_dirty(x0 as i32, y0 as i32, x1 as i32, y1 as i32);
            for dy in 0..ch {
                let dst = (y0 + dy) * CANVAS_W + x0;
                self.canvas.pixels[dst..dst + cw].copy_from_slice(&px[dy * cw..dy * cw + cw]);
            }
            return;
        }
        // Start from a clean area so the cache never captures other HUD pieces.
        self.canvas.clear_rect([x0, y0, x1, y1]);
        let r = 14.0f32;
        let (wx, wy, ww, wh) = (EZS_WIN_X, EZS_WIN_Y, EZS_WIN_W, EZS_WIN_H);
        self.canvas.draw_soft_shadow(wx, wy, ww, wh, r, 0, 14, 26.0, 175);
        self.canvas.fill_rounded_rect(wx, wy, ww, wh, r, Rgba::new(19, 13, 31, 250));
        // Tab strip.
        self.canvas
            .fill_rounded_rect_corners(wx, wy, ww, EZS_TABBAR_H, r, r, 0.0, 0.0, Rgba::new(10, 6, 19, 255));
        // Toolbar.
        self.canvas
            .fill_rect(wx, wy + EZS_TABBAR_H, ww, EZS_TOOLBAR_H, Rgba::new(31, 23, 49, 255));
        self.canvas.fill_rect(
            wx,
            wy + EZS_TABBAR_H + EZS_TOOLBAR_H - 1,
            ww,
            1,
            Rgba::new(255, 255, 255, 18),
        );
        // Status bar.
        let sy = wy + wh - EZS_STATUS_H;
        self.canvas
            .fill_rounded_rect_corners(wx, sy, ww, EZS_STATUS_H, 0.0, 0.0, r, r, Rgba::new(10, 6, 19, 255));
        self.canvas.fill_rect(wx, sy, ww, 1, Rgba::new(255, 255, 255, 16));
        // Help card.
        let list_h = EZS_LIST_ROWS as i32 * EZS_ROW_H;
        self.canvas
            .fill_rounded_rect(EZS_HELP_X, EZS_LIST_Y, EZS_HELP_W, list_h, 12.0, Rgba::new(27, 20, 42, 255));
        self.canvas.stroke_rounded_rect(
            EZS_HELP_X,
            EZS_LIST_Y,
            EZS_HELP_W,
            list_h,
            12.0,
            12.0,
            12.0,
            12.0,
            1.0,
            Rgba::new(255, 255, 255, 16),
        );
        // Window border.
        self.canvas
            .stroke_rounded_rect(wx, wy, ww, wh, r, r, r, r, 1.2, Rgba::new(178, 92, 255, 120));
        let (cw, ch) = (x1 - x0, y1 - y0);
        let mut buf = vec![0u32; cw * ch];
        for dy in 0..ch {
            let src = (y0 + dy) * CANVAS_W + x0;
            buf[dy * cw..dy * cw + cw].copy_from_slice(&self.canvas.pixels[src..src + cw]);
        }
        self.ezs_chrome_cache = Some((x0, y0, cw, ch, buf));
        self.canvas.mark_dirty(x0 as i32, y0 as i32, x1 as i32, y1 as i32);
    }

    /// EzsMenu browser-style window: tabs, back button + address bar, list of section cards,
    /// help panel with the selected option's explanation, and a key-hint status bar.
    fn draw_ezs_window(&mut self, state: &MenyooState, items: &[MenuItem]) {
        use crate::menu::{
            EZS_HELP_W, EZS_HELP_X, EZS_LIST_ROWS, EZS_LIST_W, EZS_LIST_X, EZS_LIST_Y, EZS_ROW_H,
            EZS_STATUS_H, EZS_TABBAR_H, EZS_TABS, EZS_WIN_H, EZS_WIN_W, EZS_WIN_X, EZS_WIN_Y,
        };
        let accent = Rgba::new(178, 92, 255, 255);
        let accent_soft = Rgba::new(201, 160, 255, 255);
        let text_main = Rgba::new(240, 235, 250, 255);
        let text_dim = Rgba::new(158, 146, 184, 255);
        let card = Rgba::new(27, 20, 42, 255);
        let toolbar = Rgba::new(31, 23, 49, 255);
        let hover = crate::menu::EZS_HOVER.load(std::sync::atomic::Ordering::Relaxed);
        let (status_kind, status_text) = crate::menu::ezs_status_line();
        let status_col = match status_kind {
            2 => Rgba::new(52, 211, 120, 255),
            1 => Rgba::new(245, 182, 60, 255),
            _ => Rgba::new(140, 128, 160, 255),
        };
        let active_tab = state.ezs_tab();

        self.draw_ezs_chrome();

        // ---- Tab strip: logo, tabs, close button --------------------------------------------
        let (wx, wy, ww) = (EZS_WIN_X, EZS_WIN_Y, EZS_WIN_W);
        self.canvas.fill_rounded_gradient(
            wx + 14,
            wy + 9,
            28,
            28,
            8.0,
            8.0,
            8.0,
            8.0,
            Rgba::new(196, 110, 255, 255),
            Rgba::new(112, 28, 214, 255),
            true,
        );
        let (ew, eh) = self.text.measure("E", MenuFont::Arial, 18, true);
        self.text.draw(
            &mut self.canvas,
            "E",
            wx + 14 + (28 - ew) / 2,
            wy + 9 + (28 - eh) / 2,
            MenuFont::Arial,
            18,
            true,
            Rgba::new(255, 255, 255, 255),
            None,
        );
        let (_, lh) = self.text.measure(crate::menu::EZS_MENU_NAME, MenuFont::Arial, 17, true);
        self.text.draw(
            &mut self.canvas,
            crate::menu::EZS_MENU_NAME,
            wx + 50,
            wy + (EZS_TABBAR_H - lh) / 2,
            MenuFont::Arial,
            17,
            true,
            text_main,
            None,
        );
        for (i, name) in EZS_TABS.iter().enumerate() {
            let (tx, ty, tw, th) = crate::menu::ezs_tab_rect(i);
            let is_active = i == active_tab;
            if is_active {
                self.canvas
                    .fill_rounded_rect_corners(tx, ty, tw, th, 10.0, 10.0, 0.0, 0.0, toolbar);
                self.canvas
                    .fill_rounded_rect(tx + 12, ty + 1, tw - 24, 3, 1.5, accent);
            } else {
                if hover == i + 1 {
                    self.canvas
                        .fill_rounded_rect(tx + 3, ty + 4, tw - 6, th - 10, 8.0, Rgba::new(255, 255, 255, 18));
                }
                let next_active = i + 1 == active_tab;
                if i + 1 < EZS_TABS.len() && !next_active {
                    self.canvas
                        .fill_rect(tx + tw + 1, ty + 10, 1, th - 20, Rgba::new(255, 255, 255, 26));
                }
            }
            let col = if is_active || hover == i + 1 { text_main } else { text_dim };
            let (nw, nh) = self.text.measure(name, MenuFont::Arial, 15, true);
            let dot = i == 0;
            let content_w = nw + if dot { 14 } else { 0 };
            let mut nx = tx + (tw - content_w) / 2;
            let ny = ty + (th - nh) / 2 + 1;
            if dot {
                self.canvas
                    .fill_circle((nx + 4) as f32, (ty + th / 2 + 1) as f32, 4.0, status_col);
                nx += 14;
            }
            self.text
                .draw(&mut self.canvas, name, nx, ny, MenuFont::Arial, 15, true, col, None);
        }
        let (cx, cy, cw, ch) = crate::menu::ezs_close_rect();
        if hover == 10 {
            self.canvas
                .fill_rounded_rect(cx, cy, cw, ch, 8.0, Rgba::new(214, 48, 72, 255));
        }
        let (xw, xh) = self.text.measure("✕", MenuFont::Arial, 16, false);
        self.text.draw(
            &mut self.canvas,
            "✕",
            cx + (cw - xw) / 2,
            cy + (ch - xh) / 2,
            MenuFont::Arial,
            16,
            false,
            if hover == 10 { Rgba::new(255, 255, 255, 255) } else { text_dim },
            None,
        );

        // ---- Toolbar: back button + address bar ---------------------------------------------
        let (bx, by, bw, bh) = crate::menu::ezs_back_rect();
        let can_back = state.ezs_can_go_back();
        if can_back && hover == 11 {
            self.canvas.fill_circle(
                (bx + bw / 2) as f32,
                (by + bh / 2) as f32,
                (bw / 2) as f32,
                Rgba::new(255, 255, 255, 28),
            );
        }
        self.canvas.draw_chevron(
            (bx + bw / 2 - 1) as f32,
            (by + bh / 2) as f32,
            6.5,
            2,
            if can_back { text_main } else { Rgba::new(92, 82, 112, 255) },
        );
        let ax = wx + 60;
        let ay = wy + EZS_TABBAR_H + 9;
        let aw = ww - 60 - 16;
        let ah = 36;
        self.canvas
            .fill_rounded_rect(ax, ay, aw, ah, 18.0, Rgba::new(14, 9, 25, 255));
        self.canvas.stroke_rounded_rect(
            ax,
            ay,
            aw,
            ah,
            18.0,
            18.0,
            18.0,
            18.0,
            1.0,
            Rgba::new(178, 92, 255, 80),
        );
        self.canvas
            .fill_circle((ax + 20) as f32, (ay + ah / 2) as f32, 5.0, status_col);
        let addr = state.ezs_address();
        let (scheme, rest) = addr.split_at(6.min(addr.len()));
        let (sw, shh) = self.text.measure(scheme, MenuFont::Arial, 16, false);
        let tyy = ay + (ah - shh) / 2;
        self.text
            .draw(&mut self.canvas, scheme, ax + 36, tyy, MenuFont::Arial, 16, false, text_dim, None);
        self.text.draw(
            &mut self.canvas,
            rest,
            ax + 36 + sw,
            tyy,
            MenuFont::Arial,
            16,
            true,
            text_main,
            None,
        );
        let st_fit = fit_text_ellipsis(&mut self.text, &status_text, MenuFont::Arial, 14, true, aw / 2);
        let (stw, sth) = self.text.measure(&st_fit, MenuFont::Arial, 14, true);
        let pill_w = stw + 24;
        let pill_x = ax + aw - pill_w - 6;
        self.canvas.fill_rounded_rect(
            pill_x,
            ay + 5,
            pill_w,
            ah - 10,
            13.0,
            Rgba::new(status_col.r, status_col.g, status_col.b, 34),
        );
        self.text.draw(
            &mut self.canvas,
            &st_fit,
            pill_x + 12,
            ay + (ah - sth) / 2,
            MenuFont::Arial,
            14,
            true,
            status_col,
            None,
        );

        // ---- List of section cards -------------------------------------------------------------
        let total = items.len();
        let start = crate::menu::ezs_scroll_start(state.current_op, total);
        let end = (start + EZS_LIST_ROWS).min(total);
        let (lx, ly, lw, rh) = (EZS_LIST_X, EZS_LIST_Y, EZS_LIST_W, EZS_ROW_H);
        if total == 0 {
            self.text.draw(
                &mut self.canvas,
                "Nada por aquí todavía",
                lx + 16,
                ly + 16,
                MenuFont::Arial,
                16,
                false,
                text_dim,
                None,
            );
        }
        // Cards behind each run of option rows.
        let mut run_start: Option<usize> = None;
        for idx in start..=end {
            let is_opt = idx < end && !items[idx].is_break;
            match (is_opt, run_start) {
                (true, None) => run_start = Some(idx),
                (false, Some(a)) => {
                    let y = ly + (a - start) as i32 * rh;
                    let h = (idx - a) as i32 * rh;
                    self.canvas.fill_rounded_rect(lx, y, lw, h, 12.0, card);
                    self.canvas.stroke_rounded_rect(
                        lx,
                        y,
                        lw,
                        h,
                        12.0,
                        12.0,
                        12.0,
                        12.0,
                        1.0,
                        Rgba::new(255, 255, 255, 14),
                    );
                    run_start = None;
                }
                _ => {}
            }
        }
        let any_icon = items[start..end]
            .iter()
            .any(|it| !it.is_break && detect_menu_icon(it, state.current_sub).is_some());
        let mut selected: Option<&MenuItem> = None;
        for idx in start..end {
            let item = &items[idx];
            let ry = ly + (idx - start) as i32 * rh;
            if item.is_break {
                let raw = item.label.trim().trim_matches('-').trim().to_uppercase();
                let shown = fit_text_ellipsis(&mut self.text, &raw, MenuFont::Arial, 13, true, lw - 12);
                let (_, bh2) = self.text.measure(&shown, MenuFont::Arial, 13, true);
                self.text.draw(
                    &mut self.canvas,
                    &shown,
                    lx + 6,
                    ry + rh - bh2 - 8,
                    MenuFont::Arial,
                    13,
                    true,
                    accent_soft,
                    None,
                );
                continue;
            }
            let is_sel = idx == state.current_op;
            if is_sel {
                selected = Some(item);
            }
            let prev_opt = idx > start && !items[idx - 1].is_break;
            if prev_opt && !is_sel && idx - 1 != state.current_op {
                self.canvas
                    .fill_rect(lx + 16, ry, lw - 32, 1, Rgba::new(255, 255, 255, 13));
            }
            if is_sel {
                self.canvas
                    .fill_rounded_rect(lx + 4, ry + 3, lw - 8, rh - 6, 9.0, Rgba::new(150, 60, 255, 72));
                self.canvas
                    .fill_rounded_rect(lx + 5, ry + 11, 3, rh - 22, 1.5, accent);
            }
            let cyf = ry as f32 + rh as f32 * 0.5;
            let re = lx + lw - 18;
            let text_col = if is_sel { Rgba::new(255, 255, 255, 255) } else { text_main };
            let max_right = (lw * 45) / 100;
            let (right_w, right_txt) = match &item.right {
                ItemRight::None => (0, None),
                ItemRight::SubmenuArrow => (18, None),
                ItemRight::ToggleGlobe(_) => (44, None),
                ItemRight::Tick(_) => (24, None),
                ItemRight::Slider { text, .. } => {
                    let f = fit_text_ellipsis(&mut self.text, text, MenuFont::Arial, 15, true, max_right - 40);
                    let (vw, _) = self.text.measure(&f, MenuFont::Arial, 15, true);
                    (vw + 40, Some(f))
                }
                ItemRight::Tag(t) => {
                    let f = fit_text_ellipsis(&mut self.text, t, MenuFont::Arial, 14, true, max_right - 24);
                    let (vw, _) = self.text.measure(&f, MenuFont::Arial, 14, true);
                    (vw + 24, Some(f))
                }
            };
            let icon = detect_menu_icon(item, state.current_sub);
            let label_x = if any_icon { lx + 50 } else { lx + 20 };
            if let Some(ic) = icon {
                let mask = *self.icons.resolve(&state.stuff_dir, ic);
                let icol = if is_sel { Rgba::new(255, 255, 255, 255) } else { accent_soft };
                self.canvas.blit_alpha_mask(lx + 28, ry + rh / 2, ICON_SZ, &mask, icol);
            }
            let max_label = (re - right_w - 12 - label_x).max(60);
            let label = fit_text_ellipsis(&mut self.text, &item.label, MenuFont::Arial, 17, is_sel, max_label);
            let (_, lh2) = self.text.measure(&label, MenuFont::Arial, 17, is_sel);
            self.text.draw(
                &mut self.canvas,
                &label,
                label_x,
                ry + (rh - lh2) / 2,
                MenuFont::Arial,
                17,
                is_sel,
                text_col,
                None,
            );
            match &item.right {
                ItemRight::None => {}
                ItemRight::SubmenuArrow => {
                    self.canvas.draw_chevron(
                        (re - 4) as f32,
                        cyf,
                        5.0,
                        3,
                        if is_sel { text_col } else { text_dim },
                    );
                }
                ItemRight::ToggleGlobe(on) => {
                    // Pill switch: purple track + knob on the right when ON.
                    let (tw2, th2) = (42, 22);
                    let tx2 = re - tw2;
                    let ty2 = ry + (rh - th2) / 2;
                    let track = if *on { Rgba::new(150, 60, 255, 255) } else { Rgba::new(255, 255, 255, 38) };
                    self.canvas.fill_rounded_rect(tx2, ty2, tw2, th2, 11.0, track);
                    let knob_x = if *on { tx2 + tw2 - 11 } else { tx2 + 11 };
                    let knob = if *on { Rgba::new(255, 255, 255, 255) } else { Rgba::new(196, 186, 214, 255) };
                    self.canvas.fill_circle(knob_x as f32, cyf, 8.0, knob);
                }
                ItemRight::Tick(on) => {
                    if *on {
                        self.canvas
                            .draw_tick((re - 8) as f32, cyf, 8.5, Rgba::new(52, 211, 120, 255));
                    }
                }
                ItemRight::Slider { adjustable, .. } => {
                    let shown = right_txt.unwrap_or_default();
                    let (vw, vh) = self.text.measure(&shown, MenuFont::Arial, 15, true);
                    let px = re - vw - 30;
                    let py = ry + (rh - 26) / 2;
                    self.canvas
                        .fill_rounded_rect(px, py, vw + 30, 26, 13.0, Rgba::new(255, 255, 255, 18));
                    if *adjustable {
                        self.canvas.draw_chevron((px + 9) as f32, cyf, 4.5, 2, text_dim);
                        self.canvas
                            .draw_chevron((px + vw + 21) as f32, cyf, 4.5, 3, text_dim);
                    }
                    self.text.draw(
                        &mut self.canvas,
                        &shown,
                        px + 15,
                        ry + (rh - vh) / 2,
                        MenuFont::Arial,
                        15,
                        true,
                        text_col,
                        None,
                    );
                }
                ItemRight::Tag(_) => {
                    let shown = right_txt.unwrap_or_default();
                    let (vw, vh) = self.text.measure(&shown, MenuFont::Arial, 14, true);
                    let px = re - vw - 20;
                    let py = ry + (rh - 26) / 2;
                    self.canvas
                        .fill_rounded_rect(px, py, vw + 20, 26, 13.0, Rgba::new(255, 255, 255, 16));
                    self.text.draw(
                        &mut self.canvas,
                        &shown,
                        px + 10,
                        ry + (rh - vh) / 2,
                        MenuFont::Arial,
                        14,
                        true,
                        if is_sel { text_col } else { accent_soft },
                        None,
                    );
                }
            }
        }
        // Scrollbar.
        let track_h = EZS_LIST_ROWS as i32 * rh;
        if total > EZS_LIST_ROWS {
            let tx = lx + lw + 8;
            self.canvas
                .fill_rounded_rect(tx, ly, 5, track_h, 2.5, Rgba::new(255, 255, 255, 14));
            let thumb_h = ((track_h as usize * EZS_LIST_ROWS) / total).max(36) as i32;
            let max_start = total - EZS_LIST_ROWS;
            let thumb_y = ly + ((track_h - thumb_h) as usize * start / max_start.max(1)) as i32;
            self.canvas
                .fill_rounded_rect(tx, thumb_y, 5, thumb_h, 2.5, Rgba::new(178, 92, 255, 190));
        }

        // ---- Help panel ------------------------------------------------------------------------
        let (hx, hw) = (EZS_HELP_X, EZS_HELP_W);
        let inner_w = hw - 40;
        self.text
            .draw(&mut self.canvas, "AYUDA", hx + 20, ly + 18, MenuFont::Arial, 12, true, accent_soft, None);
        let mut y = ly + 42;
        if let Some(sel) = selected {
            for line in wrap_lines(&mut self.text, &sel.label, MenuFont::Arial, 19, true, inner_w, 3) {
                self.text
                    .draw(&mut self.canvas, &line, hx + 20, y, MenuFont::Arial, 19, true, text_main, None);
                y += 25;
            }
            y += 8;
            self.canvas
                .fill_rect(hx + 20, y, inner_w, 1, Rgba::new(255, 255, 255, 20));
            y += 14;
            let status_top = ly + track_h - 112;
            let max_lines = ((status_top - 12 - y) / 21).max(1) as usize;
            for line in wrap_lines(&mut self.text, &sel.description, MenuFont::Arial, 15, false, inner_w, max_lines) {
                self.text.draw(
                    &mut self.canvas,
                    &line,
                    hx + 20,
                    y,
                    MenuFont::Arial,
                    15,
                    false,
                    Rgba::new(214, 206, 232, 255),
                    None,
                );
                y += 21;
            }
        } else {
            self.text.draw(
                &mut self.canvas,
                "Elige una opción para ver qué hace.",
                hx + 20,
                y,
                MenuFont::Arial,
                15,
                false,
                text_dim,
                None,
            );
        }
        // Connection box at the bottom of the help panel.
        let bxx = hx + 12;
        let byy = ly + track_h - 104;
        let bww = hw - 24;
        self.canvas
            .fill_rounded_rect(bxx, byy, bww, 92, 10.0, Rgba::new(16, 10, 28, 255));
        self.text
            .draw(&mut self.canvas, "CONEXIÓN", bxx + 14, byy + 12, MenuFont::Arial, 12, true, text_dim, None);
        self.canvas
            .fill_circle((bxx + 19) as f32, (byy + 45) as f32, 5.0, status_col);
        let st_line = fit_text_ellipsis(&mut self.text, &status_text, MenuFont::Arial, 15, true, bww - 44);
        self.text
            .draw(&mut self.canvas, &st_line, bxx + 32, byy + 35, MenuFont::Arial, 15, true, status_col, None);
        let st = crate::coop::status();
        let extra = if st.mode == crate::coop::COOP_MODE_HOST && !st.lan_ipv4_display.is_empty() {
            format!("Tu IP: {}", st.lan_ipv4_display)
        } else if st.mode == crate::coop::COOP_MODE_CLIENT && !st.remote_addr.is_empty() {
            format!("Sala: {}", st.remote_addr)
        } else {
            "Conéctate desde la pestaña Sala.".to_owned()
        };
        let extra = fit_text_ellipsis(&mut self.text, &extra, MenuFont::Arial, 14, false, bww - 28);
        self.text
            .draw(&mut self.canvas, &extra, bxx + 14, byy + 62, MenuFont::Arial, 14, false, text_dim, None);

        // ---- Status bar: key hints + position ----------------------------------------------
        let sy = wy + EZS_WIN_H - EZS_STATUS_H;
        let use_ps = state_use_playstation_glyphs(state);
        let open_key = crate::config::vk_name(state.cfg.open_key_vk);
        let hints: Vec<(String, &str)> = if state.using_controller {
            vec![
                ("↑ ↓".into(), "Moverse"),
                ((if use_ps { "✕" } else { "A" }).into(), "Elegir"),
                ("← →".into(), "Pestañas"),
                ((if use_ps { "○" } else { "B" }).into(), "Atrás"),
            ]
        } else {
            vec![
                ("↑ ↓".into(), "Moverse"),
                ("Enter".into(), "Elegir"),
                ("← →".into(), "Pestañas"),
                ("Retroceso".into(), "Atrás"),
                (open_key, "Cerrar"),
            ]
        };
        let mut hx2 = wx + 18;
        for (key, label) in &hints {
            let (kw, kh) = self.text.measure(key, MenuFont::Arial, 12, true);
            let kp = kw + 14;
            let ky = sy + (EZS_STATUS_H - 20) / 2;
            self.canvas
                .fill_rounded_rect(hx2, ky, kp, 20, 5.0, Rgba::new(255, 255, 255, 24));
            self.text.draw(
                &mut self.canvas,
                key,
                hx2 + 7,
                ky + (20 - kh) / 2,
                MenuFont::Arial,
                12,
                true,
                text_main,
                None,
            );
            hx2 += kp + 7;
            let (lw2, lh3) = self.text.measure(label, MenuFont::Arial, 13, false);
            self.text.draw(
                &mut self.canvas,
                label,
                hx2,
                sy + (EZS_STATUS_H - lh3) / 2,
                MenuFont::Arial,
                13,
                false,
                text_dim,
                None,
            );
            hx2 += lw2 + 20;
        }
        let count = if total == 0 {
            "EzsMenu".to_owned()
        } else {
            let opts = items.iter().filter(|it| !it.is_break).count();
            let pos = items[..=state.current_op.min(total - 1)]
                .iter()
                .filter(|it| !it.is_break)
                .count();
            format!("{pos} / {opts}")
        };
        let (cw2, chh) = self.text.measure(&count, MenuFont::Arial, 13, true);
        self.text.draw(
            &mut self.canvas,
            &count,
            wx + ww - 18 - cw2,
            sy + (EZS_STATUS_H - chh) / 2,
            MenuFont::Arial,
            13,
            true,
            text_dim,
            None,
        );
    }

    fn draw_menu_panel(&mut self, state: &MenyooState, items: &[MenuItem], phase: f32, now: Instant) {
        if state.cfg.modern_ui {
            self.draw_menu_panel_modern(state, items, phase, now);
            return;
        }
        let cfg = &state.cfg;
        let total = items.len();
        let visible_rows = total.min(MENU_MAXOP);

        // Exact 1:1 MAFINS `Menu.cpp` normalized geometry mapped to 1920x1080:
        // width = 0.20 (384px), center_x = 0.16 (left_x = 0.06 = 115px),
        // options top = 0.159 (172px), row_h = 0.035 (38px), footer_h = 0.0345 (37px).
        // Clamped safely inside the 1920x1080 virtual canvas so extreme `menu_pos_x`/`y` configs
        // or ultrawide/4K layouts never push header/footer off-screen (default `(0, 0)` untouched!).
        let menu_w = crate::menu::MENU_PANEL_W;
        let banner_h = 90i32; // 0.083 * 1080 = 89.64px
        let lower_stripe_h = 22i32; // 0.020 * 1080 = 21.6px (shop-banner menus only!)
        let row_h = 38i32; // 0.035 * 1080 = 37.8px
        let footer_h = 37i32; // 0.0345 * 1080 = 37.26px
        let menu_x = (((0.06 + cfg.menu_pos_x) * CANVAS_W as f32).round() as i32)
            .clamp(16, CANVAS_W as i32 - menu_w - 16);
        let max_list_y =
            (CANVAS_H as i32 - (visible_rows as i32) * row_h - footer_h - 16).max(banner_h + lower_stripe_h + 12);
        let list_y = (((0.159 + cfg.menu_pos_y) * CANVAS_H as f32).round() as i32)
            .clamp(banner_h + lower_stripe_h + 12, max_list_y);

        // Exact `Menu.cpp` lines 374-425 shop-banner rule (`titletext_ALPHA_DIS_TEMP`):
        // ONLY shop submenus (Weapon Options, Vehicle Spawner, Menyoo Customs) draw a
        // graphic banner ABOVE a 22px `titlebox`-colored lower stripe; ALL other menus
        // draw one clean 90px `Gradient_Nav` titlebox flush against the options list!
        let shop_banner = if cfg.category_banners && !cfg.rainbow_mode {
            match state.current_sub {
                SubmenuId::WeaponOptions | SubmenuId::WeaponAttachments | SubmenuId::WeaponFunMods => Some(1u8), // shopui_title_gunclub (AMMU-NATION)
                SubmenuId::VehicleCustoms
                | SubmenuId::VehicleLscMods
                | SubmenuId::VehicleExtras
                | SubmenuId::VehicleDoors
                | SubmenuId::SavedVehicles
                | SubmenuId::VehicleTechSystems => {
                    Some(2u8)
                } // shopui_title_carmod (MENYOO CUSTOMS)
                SubmenuId::VehicleSpawner => Some(3u8),        // shopui_title_carmod2 (GARAGE)
                _ => None,
            }
        } else {
            None
        };

        let raw_title = state.current_title();
        let title = crate::i18n::tr(&raw_title);
        let header_y = if let Some(kind) = shop_banner {
            // Shop artwork sits at y_center = 0.0989 (top = list_y - 112, h = 90)
            let shop_y = list_y - banner_h - lower_stripe_h;
            self.draw_category_banner_art(menu_x, shop_y, menu_w, banner_h, kind);
            // Exact `Menu.cpp` line 421: 22px lower stripe in `titlebox` color (`Gradient_Nav`)
            let stripe_y = list_y - lower_stripe_h;
            self.canvas.fill_gradient_nav(
                menu_x,
                stripe_y,
                menu_w,
                lower_stripe_h,
                cfg.titlebox,
                cfg.gradients,
            );
            // `Menu.cpp` line 1136: small centered title in the lower stripe. Menyoo calls
            // `setupdraw(font_title, 0.26, centred, !right, outline = false, ...)`, so no outline here.
            let stripe_title = fit_text_ellipsis(
                &mut self.text,
                &title,
                cfg.font_title,
                16,
                true,
                menu_w - 16,
            );
            let (tw, th) = self.text.measure(&stripe_title, cfg.font_title, 16, true);
            self.text.draw(
                &mut self.canvas,
                &stripe_title,
                menu_x + (menu_w - tw) / 2,
                stripe_y + (lower_stripe_h - th) / 2,
                cfg.font_title,
                16,
                true,
                cfg.titletext,
                None,
            );
            shop_y
        } else {
            // Exact `Menu.cpp` line 410: clean 384x90 `Gradient_Nav` titlebox flush on `list_y`!
            let hy = list_y - banner_h;
            self.canvas.fill_gradient_nav(
                menu_x,
                hy,
                menu_w,
                banner_h,
                cfg.titlebox,
                cfg.gradients,
            );
            if cfg.titlebox_globe {
                self.canvas
                    .draw_titlebox_glare(menu_x, hy, menu_w, banner_h, phase);
            }
            // `AddTitle` (`Menu.cpp` lines 1141-1173): Pricedown, scale 0.75 / 0.62 / 0.51 by
            // title length, thin black `SET_TEXT_OUTLINE()` when the title colour is white.
            // Sizes are in Impact units; real Pricedown is scaled up to the same cap height.
            let title_chars = title.chars().count();
            let mut title_px = if title_chars < 15 {
                41
            } else if title_chars < 19 {
                34
            } else if title_chars < 23 {
                28
            } else {
                23
            };
            let max_title_w = menu_w - 68;
            let (mut tw, mut th) = self.text.measure(&title, cfg.font_title, title_px, true);
            while tw > max_title_w && title_px > 16 {
                title_px -= 2;
                let (nw, nh) = self.text.measure(&title, cfg.font_title, title_px, true);
                tw = nw;
                th = nh;
            }
            let title_shown = if tw > max_title_w {
                let fitted = fit_text_ellipsis(
                    &mut self.text,
                    &title,
                    cfg.font_title,
                    title_px,
                    true,
                    max_title_w,
                );
                let (nw, nh) = self.text.measure(&fitted, cfg.font_title, title_px, true);
                tw = nw;
                th = nh;
                fitted
            } else {
                title.into_owned()
            };
            // Reserve 54px on the right for the clickable animated Magnifying Glass Search Button.
            let title_right_limit = menu_x + menu_w - 54;
            let tx = if cfg.centre_title {
                (menu_x + (menu_w - tw) / 2)
                    .min(title_right_limit - tw)
                    .max(menu_x + 12)
            } else {
                menu_x + 12
            };
            // Menyoo anchors the title a little below the box's middle (`y = 0.1 + offset`).
            let ty = hy + (banner_h - th) / 2 + 3;
            let outline = if cfg.titletext.r > 240 && cfg.titletext.g > 240 && cfg.titletext.b > 240 {
                Some((Rgba::new(0, 0, 0, 235), if title_px >= 34 { 2 } else { 1 }))
            } else {
                None
            };
            self.text.draw(
                &mut self.canvas,
                &title_shown,
                tx,
                ty,
                cfg.font_title,
                title_px,
                true,
                cfg.titletext,
                outline,
            );
            hy
        };

        // Clickable animated Magnifying Glass Search Button inside Classic header banner!
        self.draw_header_search_button(state, visible_rows, cfg.accent, false, now);

        // --- OPTIONS BACKGROUND (`CommonMenu/Gradient_Bgd`) ---
        let list_h = (visible_rows as i32) * row_h;
        self.canvas
            .fill_gradient_bg(menu_x, list_y, menu_w, list_h, cfg.bg, cfg.gradients);

        // Exact Menyoo scroll window (`Menu.cpp` lines 1181-1201):
        let cur_1 = state.current_op + 1;
        let start_idx = if total <= MENU_MAXOP || cur_1 < MENU_SCROLLOP {
            0
        } else if cur_1 > total.saturating_sub(MENU_BETOP) {
            total.saturating_sub(MENU_MAXOP)
        } else {
            cur_1 - MENU_SCROLLOP
        };
        let end_idx = (start_idx + MENU_MAXOP).min(total);

        let mut selected_item: Option<&MenuItem> = None;
        let mut selected_row_y = list_y;

        for (vis_i, idx) in (start_idx..end_idx).enumerate() {
            let item = &items[idx];
            let ry = list_y + (vis_i as i32) * row_h;
            let is_sel = idx == state.current_op && !item.is_break;

            if is_sel {
                selected_item = Some(item);
                selected_row_y = ry;
                self.canvas.fill_gradient_nav(
                    menu_x,
                    ry,
                    menu_w,
                    row_h,
                    cfg.selectionhi,
                    cfg.gradients,
                );
            }

            if item.is_break {
                // Exact `AddBreak` (`Menu.cpp` lines 1407-1445): HouseScript italic, no heavy outline.
                let brk_lbl = crate::i18n::tr(&item.label);
                let max_brk_w = (menu_w - 20).max(60);
                let mut brk_px = 21i32;
                let (mut bw, mut bh) = self.text.measure(&brk_lbl, cfg.font_breaks, brk_px, false);
                while bw > max_brk_w && brk_px > 14 {
                    brk_px -= 1;
                    let (nw, nh) = self.text.measure(&brk_lbl, cfg.font_breaks, brk_px, false);
                    bw = nw;
                    bh = nh;
                }
                let brk_shown = if bw > max_brk_w {
                    let fitted = fit_text_ellipsis(
                        &mut self.text,
                        &brk_lbl,
                        cfg.font_breaks,
                        brk_px,
                        false,
                        max_brk_w,
                    );
                    let (nw, nh) = self.text.measure(&fitted, cfg.font_breaks, brk_px, false);
                    bw = nw;
                    bh = nh;
                    fitted
                } else {
                    brk_lbl.into_owned()
                };
                let bx = if cfg.centre_breaks {
                    menu_x + (menu_w - bw) / 2
                } else {
                    menu_x + 12
                };
                self.text.draw(
                    &mut self.canvas,
                    &brk_shown,
                    bx,
                    ry + (row_h - bh) / 2,
                    cfg.font_breaks,
                    brk_px,
                    false,
                    cfg.optionbreaks,
                    None,
                );
                continue;
            }

            let row_font = if is_sel { cfg.font_selection } else { cfg.font_options };
            let text_col = if is_sel { cfg.selectedtext } else { cfg.optiontext };
            // Font 4 at scale 0.40 has a ~14px cap height at 1080p in real Menyoo; `Menu.cpp`
            // line 1210 drops Font 0 (`Arial`) to 0.33.
            let opt_px = if matches!(row_font, MenuFont::Arial) { 17 } else { 21 };
            let right_edge = menu_x + menu_w - 8;
            let max_right_w = (menu_w * RIGHT_CONTROL_MAX_FRAC_NUM) / RIGHT_CONTROL_MAX_FRAC_DEN;

            // Prepare right-side control text & reserve horizontal space so Classic labels
            // never collide with toggles/sliders/tags or overflow the 384px panel.
            let (right_reserved, right_text_fitted) = match &item.right {
                ItemRight::None => (0, None),
                ItemRight::SubmenuArrow => {
                    let glyph = if matches!(row_font, MenuFont::Pricedown | MenuFont::Caps) {
                        "=="
                    } else {
                        ">"
                    };
                    let (gw, _) = self.text.measure(glyph, row_font, opt_px, false);
                    (gw + 14, None)
                }
                ItemRight::ToggleGlobe(_) => (34, None),
                ItemRight::Tick(_) => (26, None),
                ItemRight::Slider { text, adjustable } => {
                    let tr_val = crate::i18n::tr(text);
                    let pad = if is_sel && *adjustable { 34 } else { 10 };
                    let max_val_w = (max_right_w - pad).max(40);
                    let fitted = fit_text_ellipsis(
                        &mut self.text,
                        &tr_val,
                        MenuFont::Arial,
                        15,
                        false,
                        max_val_w,
                    );
                    let (vw, _) = self.text.measure(&fitted, MenuFont::Arial, 15, false);
                    (vw + pad, Some(fitted))
                }
                ItemRight::Tag(tag) => {
                    let tr_tag = crate::i18n::tr(tag);
                    let pad = 10;
                    let max_tag_w = (max_right_w - pad).max(40);
                    let fitted = fit_text_ellipsis(
                        &mut self.text,
                        &tr_tag,
                        MenuFont::Arial,
                        15,
                        false,
                        max_tag_w,
                    );
                    let (vw, _) = self.text.measure(&fitted, MenuFont::Arial, 15, false);
                    (vw + pad, Some(fitted))
                }
            };

            let span_left = menu_x + 12;
            let span_right = (right_edge - right_reserved - 6).max(span_left + 48);
            let max_label_w = (span_right - span_left).max(48);
            let tr_label = crate::i18n::tr(&item.label);
            let label_shown = fit_text_ellipsis(
                &mut self.text,
                &tr_label,
                row_font,
                opt_px,
                false,
                max_label_w,
            );
            let (lw, lh) = self.text.measure(&label_shown, row_font, opt_px, false);
            let lx = compute_row_text_x(span_left, span_right, lw, cfg.centre_options);
            let ly = ry + (row_h - lh) / 2;
            self.text.draw(
                &mut self.canvas,
                &label_shown,
                lx,
                ly,
                row_font,
                opt_px,
                false,
                text_col,
                None,
            );

            // Right-side indicator (Submenu `"  ~b~>"`, `rankglobe_21x21_colour`, Tick, `< Value >`, Tag).
            let cy = ry as f32 + row_h as f32 * 0.5;
            match &item.right {
                ItemRight::None => {}
                ItemRight::SubmenuArrow => {
                    // Exact `Menu.cpp` lines 1216-1235: `"  ~b~>"` (or `"  ~b~=="` for Pricedown/Caps)
                    // in native GTA `HUD_COLOUR_BLUE` (93, 182, 229)!
                    let glyph = if matches!(row_font, MenuFont::Pricedown | MenuFont::Caps) {
                        "=="
                    } else {
                        ">"
                    };
                    let arrow_col = Rgba::new(93, 182, 229, 255);
                    self.text.draw(
                        &mut self.canvas,
                        glyph,
                        lx + lw + 10,
                        ly,
                        row_font,
                        opt_px,
                        false,
                        arrow_col,
                        None,
                    );
                }
                ItemRight::ToggleGlobe(on) => {
                    // `Menu.cpp` lines 1300-1315: centre sits 0.002 + 0.011 (25px) in from the edge.
                    self.canvas
                        .draw_rank_globe((right_edge - 17) as f32, cy, 10.5, *on);
                }
                ItemRight::Tick(active) => {
                    if *active {
                        self.canvas.draw_tick(
                            (right_edge - 12) as f32,
                            cy,
                            9.5,
                            if is_sel {
                                cfg.selectedtext
                            } else {
                                cfg.optiontext
                            },
                        );
                    }
                }
                ItemRight::Slider { text, adjustable } => {
                    // Exact `AddNumber`/`AddTexter` (`Menu.cpp` lines 1455-1484):
                    // Font 0 (`ChaletLondon`) at compact scale 0.26 (~17px) + solid `arrowleft`/`arrowright`!
                    let shown = right_text_fitted.as_deref().unwrap_or(text.as_str());
                    let (vw, vh) = self.text.measure(shown, MenuFont::Arial, 15, false);
                    let vy = ry + (row_h - vh) / 2;
                    if is_sel && *adjustable {
                        let vx = right_edge - vw - 16;
                        self.canvas.draw_chevron((vx - 9) as f32, cy, 5.5, 2, text_col);
                        self.text.draw(
                            &mut self.canvas,
                            shown,
                            vx,
                            vy,
                            MenuFont::Arial,
                            15,
                            false,
                            text_col,
                            None,
                        );
                        self.canvas.draw_chevron((right_edge - 6) as f32, cy, 5.5, 3, text_col);
                    } else {
                        self.text.draw(
                            &mut self.canvas,
                            shown,
                            right_edge - vw - 4,
                            vy,
                            MenuFont::Arial,
                            15,
                            false,
                            text_col,
                            None,
                        );
                    }
                }
                ItemRight::Tag(tag) => {
                    let shown = right_text_fitted.as_deref().unwrap_or(tag.as_str());
                    let (vw, vh) = self.text.measure(shown, MenuFont::Arial, 15, false);
                    let col = if is_sel { cfg.selectedtext } else { cfg.optiontext };
                    self.text.draw(
                        &mut self.canvas,
                        shown,
                        right_edge - vw - 4,
                        ry + (row_h - vh) / 2,
                        MenuFont::Arial,
                        15,
                        false,
                        col,
                        None,
                    );
                }
            }
        }

        // --- THIN WHITE LINE OVER FOOTER (`Menu.cpp` lines 449-453, exact 1px white rule) ---
        let footer_y = list_y + list_h;
        if cfg.thin_line_over_footer {
            self.canvas
                .fill_rect(menu_x, footer_y, menu_w, 1, Rgba::new(255, 255, 255, 255));
        }

        // --- FOOTER / SCROLLER BAR (`Menu.cpp` lines 443-480: CLEAN! No left watermark!) ---
        self.canvas.fill_gradient_nav(
            menu_x,
            footer_y + i32::from(cfg.thin_line_over_footer),
            menu_w,
            footer_h - i32::from(cfg.thin_line_over_footer),
            cfg.titlebox,
            cfg.gradients,
        );

        // Centered `shop_arrows_upANDdown` (two outline chevrons) only when the list scrolls.
        if total > MENU_MAXOP {
            let fcx = (menu_x + menu_w / 2) as f32;
            let fcy = footer_y as f32 + footer_h as f32 * 0.5;
            self.canvas.draw_scroll_arrows(fcx, fcy, cfg.optioncount);
        }

        // Right-aligned option count (`1 / 10`) in `GTAfont::Arial` scale 0.26.
        let count_str = format!("{} / {}", state.current_op + 1, total);
        let (cw, ch) = self.text.measure(&count_str, MenuFont::Arial, 16, false);
        self.text.draw(
            &mut self.canvas,
            &count_str,
            menu_x + menu_w - cw - 8,
            footer_y + (footer_h - ch) / 2,
            MenuFont::Arial,
            16,
            false,
            cfg.optioncount,
            None,
        );

        // --- OPTIONAL DESCRIPTION BAR (OFF by default for pure 1:1 Menyoo silhouette!) ---
        if cfg.show_description_bar
            && let Some(sel) = selected_item
            && !sel.description.is_empty()
        {
            let desc_y = footer_y + footer_h + 4;
            let max_desc_w = menu_w - 20;
            let desc_tr = crate::i18n::tr(&sel.description);
            let lines = wrap_text(&mut self.text, &desc_tr, MenuFont::Arial, 15, max_desc_w);
            let desc_h = 12 + (lines.len() as i32) * 18;
            self.canvas
                .fill_rect(menu_x, desc_y, menu_w, desc_h, Rgba::new(0, 0, 0, 195));
            self.canvas
                .fill_rect(menu_x, desc_y, menu_w, 2, cfg.titlebox);
            for (li, line) in lines.iter().enumerate() {
                self.text.draw(
                    &mut self.canvas,
                    line,
                    menu_x + 10,
                    desc_y + 6 + (li as i32) * 18,
                    MenuFont::Arial,
                    15,
                    false,
                    Rgba::new(240, 240, 240, 245),
                    None,
                );
            }
        }

        // --- FLOATING COLOUR PREVIEW SWATCH (`Menu.cpp` lines 1703-1717: exact 192x96 swatch!) ---
        if let Some(sel) = selected_item
            && let Some(prev) = sel.preview_colour
        {
            let sw = 192i32; // 0.10 * 1920
            let sh = 96i32;  // 0.0889 * 1080
            let sx = if menu_x + menu_w + sw + 32 < CANVAS_W as i32 {
                menu_x + menu_w + 27
            } else {
                (menu_x - sw - 27).max(12)
            };
            let sy = selected_row_y.clamp(header_y, CANVAS_H as i32 - sh - 24);
            self.canvas
                .fill_rect(sx - 3, sy - 3, sw + 6, sh + 6, Rgba::new(0, 0, 0, 212));
            self.canvas
                .fill_rect(sx, sy, sw, sh, Rgba::new(prev.r, prev.g, prev.b, 255));
        } else if cfg.show_previews
            && let Some(sel) = selected_item
            && let Some(spec) = sel.preview_spec.as_ref()
        {
            self.draw_preview_card(state, spec, menu_x, header_y, menu_w);
        }
    }

    /// Modern Revamp rounded glass card renderer (`cfg.modern_ui == true`).
    /// Preserves exact `(menu_x, list_y, menu_w=384, row_h=38)` row hit-testing coordinates
    /// while rendering an anti-aliased SDF rounded card with soft ambient drop shadow,
    /// diagonal theme gradient header/footer, inset rounded selection pill, glowing emerald
    /// toggles, and crisp theme-tinted outer border glow across all 16 built-in themes.
    fn draw_menu_panel_modern(
        &mut self,
        state: &MenyooState,
        items: &[MenuItem],
        phase: f32,
        now: Instant,
    ) {
        let cfg = &state.cfg;
        let pal = derive_modern_palette(cfg);
        let total = items.len();
        let visible_rows = total.min(MENU_MAXOP);

        // Exact mouse hit-testing geometry (`menu.rs:3335`), safely clamped to the 1920x1080 canvas:
        let menu_w = crate::menu::MENU_PANEL_W;
        let row_h = 38i32;
        let list_h = (visible_rows as i32) * row_h;

        let card_r = 14.0f32;
        let pad_v = 8i32;
        let banner_h = 84i32;
        let footer_h = 38i32;

        let menu_x = (((0.06 + cfg.menu_pos_x) * CANVAS_W as f32).round() as i32)
            .clamp(16, CANVAS_W as i32 - menu_w - 16);
        let min_list_y = banner_h + pad_v + 12;
        let max_list_y = (CANVAS_H as i32 - list_h - pad_v - footer_h - 16).max(min_list_y);
        let list_y = (((0.159 + cfg.menu_pos_y) * CANVAS_H as f32).round() as i32)
            .clamp(min_list_y, max_list_y);

        let body_y = list_y - pad_v;
        let body_h = list_h + pad_v * 2;
        let header_y = body_y - banner_h;
        let footer_y = body_y + body_h;
        let card_h = (footer_y + footer_h) - header_y;

        // 1-3, 5-6 (Static Card Chrome): soft shadow + glass body + header/footer gradients +
        // divider rules + outer glow border — cached into a tight offscreen buffer so warm redraws
        // blit in ~0.04 ms instead of re-evaluating SDF gradients and borders every tick!
        let card_key = ModernCardCacheKey {
            menu_x,
            header_y,
            menu_w,
            card_h,
            banner_h,
            footer_h,
            gradients: cfg.gradients,
            body_bg: pal.body_bg,
            head_top: pal.head_top,
            head_bot: pal.head_bot,
            foot_top: pal.foot_top,
            foot_bot: pal.foot_bot,
            border: pal.border,
        };
        let can_cache_card = !cfg.cinematic_bars
            && (cfg.menu_pos_x.abs() < 0.15
                || (cfg.crosshair_style == 0 && !cfg.display_compass));
        let used_card_cache = if can_cache_card
            && let Some(ref cached) = self.modern_card_cache
            && cached.key == card_key
        {
            self.canvas.mark_dirty(
                cached.x0 as i32,
                cached.y0 as i32,
                (cached.x0 + cached.w) as i32,
                (cached.y0 + cached.h) as i32,
            );
            for dy in 0..cached.h {
                let dst_off = (cached.y0 + dy) * CANVAS_W + cached.x0;
                let src_off = dy * cached.w;
                self.canvas.pixels[dst_off..dst_off + cached.w]
                    .copy_from_slice(&cached.pixels[src_off..src_off + cached.w]);
            }
            true
        } else {
            self.canvas
                .draw_soft_shadow(menu_x, header_y, menu_w, card_h, card_r, 0, 10, 18.0, 155);
            self.canvas
                .fill_rounded_rect(menu_x, header_y, menu_w, card_h, card_r, pal.body_bg);
            if cfg.gradients {
                self.canvas.fill_rounded_gradient(
                    menu_x,
                    header_y,
                    menu_w,
                    banner_h,
                    card_r,
                    card_r,
                    0.0,
                    0.0,
                    pal.head_top,
                    pal.head_bot,
                    true,
                );
            } else {
                self.canvas.fill_rounded_rect_corners(
                    menu_x,
                    header_y,
                    menu_w,
                    banner_h,
                    card_r,
                    card_r,
                    0.0,
                    0.0,
                    pal.head_top,
                );
            }
            // Subtle 1px highlight rule along header bottom edge for depth separation.
            self.canvas.fill_rect(
                menu_x + 2,
                header_y + banner_h - 1,
                menu_w - 4,
                1,
                Rgba::new(255, 255, 255, 48),
            );
            // Bottom-rounded theme-gradient footer bar & 1px top highlight rule.
            if cfg.gradients {
                self.canvas.fill_rounded_gradient(
                    menu_x,
                    footer_y,
                    menu_w,
                    footer_h,
                    0.0,
                    0.0,
                    card_r,
                    card_r,
                    pal.foot_top,
                    pal.foot_bot,
                    true,
                );
            } else {
                self.canvas.fill_rounded_rect_corners(
                    menu_x,
                    footer_y,
                    menu_w,
                    footer_h,
                    0.0,
                    0.0,
                    card_r,
                    card_r,
                    pal.foot_top,
                );
            }
            self.canvas.fill_rect(
                menu_x + 2,
                footer_y,
                menu_w - 4,
                1,
                Rgba::new(255, 255, 255, 52),
            );
            // Crisp 1.5px theme-tinted outer glow border tying the entire rounded card together.
            self.canvas.stroke_rounded_rect(
                menu_x,
                header_y,
                menu_w,
                card_h,
                card_r,
                card_r,
                card_r,
                card_r,
                1.5,
                pal.border,
            );

            if can_cache_card {
                let pad = 20i32;
                let x0 = (menu_x - pad).clamp(0, CANVAS_W as i32) as usize;
                let y0 = (header_y - pad).clamp(0, CANVAS_H as i32) as usize;
                let x1 = (menu_x + menu_w + pad).clamp(0, CANVAS_W as i32) as usize;
                let y1 = (header_y + card_h + 10 + pad).clamp(0, CANVAS_H as i32) as usize;
                if x0 < x1 && y0 < y1 {
                    let cw = x1 - x0;
                    let ch = y1 - y0;
                    let mut buf = vec![0u32; cw * ch];
                    for dy in 0..ch {
                        let src_off = (y0 + dy) * CANVAS_W + x0;
                        let dst_off = dy * cw;
                        buf[dst_off..dst_off + cw]
                            .copy_from_slice(&self.canvas.pixels[src_off..src_off + cw]);
                    }
                    self.modern_card_cache = Some(CachedModernCard {
                        key: card_key,
                        x0,
                        y0,
                        w: cw,
                        h: ch,
                        pixels: buf,
                    });
                }
            }
            false
        };
        let _ = used_card_cache;

        // 3b. Shop subtitle badge & optional animated header glare.
        let shop_sub_badge: Option<&str> = if cfg.category_banners && !cfg.rainbow_mode {
            match state.current_sub {
                SubmenuId::WeaponOptions | SubmenuId::WeaponAttachments | SubmenuId::WeaponFunMods => Some("ARMORY  •  LOADOUTS"),
                SubmenuId::VehicleCustoms
                | SubmenuId::VehicleLscMods
                | SubmenuId::VehicleExtras
                | SubmenuId::VehicleDoors
                | SubmenuId::SavedVehicles
                | SubmenuId::VehicleTechSystems => Some("CUSTOMS  •  TUNING"),
                SubmenuId::VehicleSpawner => Some("GARAGE  •  SPAWNER"),
                _ => None,
            }
        } else {
            None
        };

        if cfg.titlebox_globe {
            self.canvas
                .draw_titlebox_glare_rounded(menu_x, header_y, menu_w, banner_h, card_r, card_r, phase);
        }

        // Crisp title text (auto-fit horizontally so long titles never clip).
        let raw_title = state.current_title();
        let title = crate::i18n::tr(&raw_title);
        let title_chars = title.chars().count();
        let mut title_px = if title_chars < 13 {
            42
        } else if title_chars < 17 {
            35
        } else if title_chars < 22 {
            28
        } else {
            23
        };
        // Reserve 54px right padding so long titles NEVER collide with the header search button.
        let max_title_w = menu_w - 70;
        let (mut tw, mut th) = self.text.measure(&title, cfg.font_title, title_px, true);
        while tw > max_title_w && title_px > 18 {
            title_px -= 2;
            let (nw, nh) = self.text.measure(&title, cfg.font_title, title_px, true);
            tw = nw;
            th = nh;
        }
        let title_shown = if tw > max_title_w {
            let fitted = fit_text_ellipsis(
                &mut self.text,
                &title,
                cfg.font_title,
                title_px,
                true,
                max_title_w,
            );
            let (nw, nh) = self.text.measure(&fitted, cfg.font_title, title_px, true);
            tw = nw;
            th = nh;
            fitted
        } else {
            title.into_owned()
        };
        let title_right_limit = menu_x + menu_w - 54;
        let tx = if cfg.centre_title {
            (menu_x + (menu_w - tw) / 2)
                .min(title_right_limit - tw)
                .max(menu_x + 14)
        } else {
            menu_x + 16
        };
        let title_shift_y = if shop_sub_badge.is_some() { -6 } else { 2 };
        let ty = header_y + (banner_h - th) / 2 + title_shift_y;
        let head_luma = 0.5 * (color_luma(pal.head_top) + color_luma(pal.head_bot));
        let title_outline = if color_luma(cfg.titletext) > 160.0 {
            Some((Rgba::new(4, 14, 26, 235), if title_px >= 34 { 2 } else { 1 }))
        } else if head_luma < 80.0 {
            Some((Rgba::new(0, 0, 0, 200), 1))
        } else {
            None
        };
        self.text.draw(
            &mut self.canvas,
            &title_shown,
            tx,
            ty,
            cfg.font_title,
            title_px,
            true,
            cfg.titletext,
            title_outline,
        );
        if let Some(sub_raw) = shop_sub_badge {
            let sub_tr = crate::i18n::tr(sub_raw);
            let sub_lbl = fit_text_ellipsis(
                &mut self.text,
                &sub_tr,
                MenuFont::Arial,
                11,
                true,
                (menu_w - 96).max(80),
            );
            let (sw, sh) = self.text.measure(&sub_lbl, MenuFont::Arial, 11, true);
            let pill_w = sw + 18;
            let pill_h = (sh + 4).max(16);
            let px = (menu_x + (menu_w - pill_w) / 2)
                .min(title_right_limit - pill_w)
                .max(menu_x + 14);
            let py = header_y + banner_h - pill_h - 6;
            self.canvas
                .fill_rounded_rect(px, py, pill_w, pill_h, (pill_h as f32) * 0.5, Rgba::new(6, 12, 24, 155));
            self.text.draw(
                &mut self.canvas,
                &sub_lbl,
                px + 9,
                py + (pill_h - sh) / 2,
                MenuFont::Arial,
                11,
                true,
                Rgba::new(240, 248, 255, 245),
                None,
            );
        }

        // Clickable animated Magnifying Glass Search Button inside Modern header banner!
        self.draw_header_search_button(state, visible_rows, pal.border, true, now);

        // 4. Scroll window & option rows.
        let cur_1 = state.current_op + 1;
        let start_idx = if total <= MENU_MAXOP || cur_1 < MENU_SCROLLOP {
            0
        } else if cur_1 > total.saturating_sub(MENU_BETOP) {
            total.saturating_sub(MENU_MAXOP)
        } else {
            cur_1 - MENU_SCROLLOP
        };
        let end_idx = (start_idx + MENU_MAXOP).min(total);

        let mut selected_item: Option<&MenuItem> = None;
        let mut selected_row_y = list_y;

        for (vis_i, idx) in (start_idx..end_idx).enumerate() {
            let item = &items[idx];
            let ry = list_y + (vis_i as i32) * row_h;
            let is_sel = idx == state.current_op && !item.is_break;

            if item.is_break {
                // Translate full `"---Section---"` key first (matching language packs!), then strip dashes;
                // fall back to translating the dash-stripped string if only the bare label exists.
                let full_tr = crate::i18n::tr(&item.label);
                let show_raw = if full_tr.as_ref() != item.label.as_str() {
                    let stripped = full_tr.trim().trim_matches('-').trim();
                    if stripped.is_empty() {
                        full_tr.trim().to_owned()
                    } else {
                        stripped.to_owned()
                    }
                } else {
                    let clean_lbl = item.label.trim().trim_matches('-').trim();
                    let raw_key = if clean_lbl.is_empty() {
                        item.label.trim()
                    } else {
                        clean_lbl
                    };
                    crate::i18n::tr(raw_key).into_owned()
                };
                let max_brk_w = (menu_w - 44).max(80);
                let mut brk_px = 12i32;
                let (mut bw, mut bh) = self.text.measure(&show_raw, MenuFont::Caps, brk_px, true);
                while bw > max_brk_w && brk_px > 10 {
                    brk_px -= 1;
                    let (nw, nh) = self.text.measure(&show_raw, MenuFont::Caps, brk_px, true);
                    bw = nw;
                    bh = nh;
                }
                let show = if bw > max_brk_w {
                    let fitted = fit_text_ellipsis(
                        &mut self.text,
                        &show_raw,
                        MenuFont::Caps,
                        brk_px,
                        true,
                        max_brk_w,
                    );
                    let (nw, nh) = self.text.measure(&fitted, MenuFont::Caps, brk_px, true);
                    bw = nw;
                    bh = nh;
                    fitted
                } else {
                    show_raw
                };
                let bx = if cfg.centre_breaks {
                    menu_x + (menu_w - bw) / 2
                } else {
                    menu_x + 18
                };
                let mid_y = ry + row_h / 2;
                if cfg.centre_breaks {
                    let left_w = (bx - (menu_x + 16) - 8).max(0);
                    if left_w > 4 {
                        self.canvas
                            .fill_rect(menu_x + 16, mid_y, left_w, 1, pal.break_line);
                    }
                    let right_x = bx + bw + 8;
                    let right_w = ((menu_x + menu_w - 16) - right_x).max(0);
                    if right_w > 4 {
                        self.canvas
                            .fill_rect(right_x, mid_y, right_w, 1, pal.break_line);
                    }
                } else {
                    let right_x = bx + bw + 10;
                    let right_w = ((menu_x + menu_w - 16) - right_x).max(0);
                    if right_w > 4 {
                        self.canvas
                            .fill_rect(right_x, mid_y, right_w, 1, pal.break_line);
                    }
                }
                self.text.draw(
                    &mut self.canvas,
                    &show,
                    bx,
                    ry + (row_h - bh) / 2,
                    MenuFont::Caps,
                    brk_px,
                    true,
                    pal.break_text,
                    None,
                );
                continue;
            }

            if is_sel {
                selected_item = Some(item);
                selected_row_y = ry;
                let px = menu_x + 10;
                let py = ry + 2;
                let pw = menu_w - 20;
                let ph = row_h - 4;
                self.canvas.fill_rounded_rect(px, py, pw, ph, 8.0, pal.sel_bg);
                if pal.sel_is_light {
                    // Subtle specular top lip on the bright pill
                    self.canvas.fill_rounded_rect_corners(
                        px + 2,
                        py,
                        pw - 4,
                        2,
                        4.0,
                        4.0,
                        0.0,
                        0.0,
                        Rgba::new(255, 255, 255, 95),
                    );
                }
            }

            // Use sleek modern sans (`Segoe UI` / `Chalet London`) when user keeps default Impact font;
            // honor any explicit custom font pick (`Italic`, `Caps`, `Pricedown`, `Arial`).
            let raw_font = if is_sel { cfg.font_selection } else { cfg.font_options };
            let row_font = if matches!(raw_font, MenuFont::Impact) {
                MenuFont::Arial
            } else {
                raw_font
            };
            let opt_px = match row_font {
                MenuFont::Arial => 17,
                MenuFont::Caps => 15,
                MenuFont::Pricedown => 20,
                _ => 19,
            };
            let text_col = if is_sel { pal.sel_text } else { pal.row_text };
            let right_edge = menu_x + menu_w - 16;
            let cy = ry as f32 + row_h as f32 * 0.5;

            // Cap right-side Slider/Tag pill width (<= 42% of menu_w) so long tag/slider
            // values never starve left-hand row labels, and reserve exact space so labels
            // (whether left-aligned or centered) never collide with right-side controls.
            let max_right_w = (menu_w * RIGHT_CONTROL_MAX_FRAC_NUM) / RIGHT_CONTROL_MAX_FRAC_DEN;
            let (right_reserved, right_text_fitted) = match &item.right {
                ItemRight::None => (0, None),
                ItemRight::SubmenuArrow => (20, None),
                ItemRight::ToggleGlobe(_) => (32, None),
                ItemRight::Tick(_) => (26, None),
                ItemRight::Slider { text, adjustable } => {
                    let tr_val = crate::i18n::tr(text);
                    let pad = if is_sel && *adjustable { 36 } else { 22 };
                    let max_val_w = (max_right_w - pad).max(40);
                    let fitted = fit_text_ellipsis(
                        &mut self.text,
                        &tr_val,
                        MenuFont::Arial,
                        15,
                        is_sel,
                        max_val_w,
                    );
                    let (vw, _) = self.text.measure(&fitted, MenuFont::Arial, 15, is_sel);
                    (vw + pad, Some(fitted))
                }
                ItemRight::Tag(tag) => {
                    let tr_tag = crate::i18n::tr(tag);
                    let pad = 22;
                    let max_tag_w = (max_right_w - pad).max(40);
                    let fitted = fit_text_ellipsis(
                        &mut self.text,
                        &tr_tag,
                        MenuFont::Arial,
                        14,
                        true,
                        max_tag_w,
                    );
                    let (vw, _) = self.text.measure(&fitted, MenuFont::Arial, 14, true);
                    (vw + pad, Some(fitted))
                }
            };

            let row_icon = detect_menu_icon(item, state.current_sub);
            let span_left = if row_icon.is_some() {
                menu_x + 44
            } else {
                menu_x + 20
            };
            let span_right = (right_edge - right_reserved - 6).max(span_left + 60);
            let max_label_w = (span_right - span_left).max(60);
            let tr_label = crate::i18n::tr(&item.label);
            let label_shown = fit_text_ellipsis(
                &mut self.text,
                &tr_label,
                row_font,
                opt_px,
                is_sel,
                max_label_w,
            );
            let (lw, lh) = self.text.measure(&label_shown, row_font, opt_px, is_sel);
            let lx = compute_row_text_x(span_left, span_right, lw, cfg.centre_options);
            let ly = ry + (row_h - lh) / 2;

            if let Some(icon) = row_icon {
                let icon_col = if is_sel {
                    pal.sel_text
                } else if color_luma(pal.border) > 64.0 {
                    mix_rgba(pal.row_text, pal.border, 0.34, 236)
                } else {
                    pal.row_text
                };
                let icon_cx = if cfg.centre_options {
                    lx - 15
                } else {
                    menu_x + 26
                };
                let mask = *self.icons.resolve(&state.stuff_dir, icon);
                self.canvas
                    .blit_alpha_mask(icon_cx, ry + row_h / 2, ICON_SZ, &mask, icon_col);
            }

            self.text.draw(
                &mut self.canvas,
                &label_shown,
                lx,
                ly,
                row_font,
                opt_px,
                is_sel,
                text_col,
                None,
            );

            // Right-side indicator (modern right-aligned `▸` chevron, glowing emerald toggle, clean slider/tag).
            match &item.right {
                ItemRight::None => {}
                ItemRight::SubmenuArrow => {
                    let chev_x = (right_edge - 9) as f32;
                    let chev_col = if is_sel {
                        pal.sel_text
                    } else {
                        pal.row_muted
                    };
                    self.canvas.draw_chevron(chev_x, cy + 0.5, 4.4, 3, chev_col);
                }
                ItemRight::ToggleGlobe(on) => {
                    self.canvas.draw_modern_toggle(
                        (right_edge - 10) as f32,
                        cy,
                        *on,
                        is_sel && pal.sel_is_light,
                    );
                }
                ItemRight::Tick(active) => {
                    if *active {
                        let tick_col = if is_sel && pal.sel_is_light {
                            Rgba::new(5, 150, 105, 255)
                        } else {
                            Rgba::new(16, 208, 128, 255)
                        };
                        self.canvas.draw_tick((right_edge - 10) as f32, cy, 8.5, tick_col);
                    }
                }
                ItemRight::Slider { text, adjustable } => {
                    let shown = right_text_fitted.as_deref().unwrap_or(text.as_str());
                    let (vw, vh) = self.text.measure(shown, MenuFont::Arial, 15, is_sel);
                    let vy = ry + (row_h - vh) / 2;
                    if is_sel && *adjustable {
                        let vx = right_edge - vw - 16;
                        self.canvas.draw_chevron((vx - 9) as f32, cy, 4.8, 2, text_col);
                        self.text.draw(
                            &mut self.canvas,
                            shown,
                            vx,
                            vy,
                            MenuFont::Arial,
                            15,
                            true,
                            text_col,
                            None,
                        );
                        self.canvas.draw_chevron((right_edge - 5) as f32, cy, 4.8, 3, text_col);
                    } else {
                        let pill_w = vw + 14;
                        let pill_h = 22;
                        let px = right_edge - pill_w;
                        let py = ry + (row_h - pill_h) / 2;
                        let pill_bg = if is_sel && pal.sel_is_light {
                            Rgba::new(7, 12, 22, 22)
                        } else {
                            Rgba::new(255, 255, 255, 18)
                        };
                        self.canvas.fill_rounded_rect(px, py, pill_w, pill_h, 6.0, pill_bg);
                        self.text.draw(
                            &mut self.canvas,
                            shown,
                            px + 7,
                            vy,
                            MenuFont::Arial,
                            15,
                            false,
                            text_col,
                            None,
                        );
                    }
                }
                ItemRight::Tag(tag) => {
                    let shown = right_text_fitted.as_deref().unwrap_or(tag.as_str());
                    let (vw, vh) = self.text.measure(shown, MenuFont::Arial, 14, true);
                    let pill_w = vw + 14;
                    let pill_h = 22;
                    let px = right_edge - pill_w;
                    let py = ry + (row_h - pill_h) / 2;
                    let pill_bg = if is_sel && pal.sel_is_light {
                        Rgba::new(7, 12, 22, 24)
                    } else {
                        Rgba::new(255, 255, 255, 20)
                    };
                    self.canvas.fill_rounded_rect(px, py, pill_w, pill_h, 6.0, pill_bg);
                    self.text.draw(
                        &mut self.canvas,
                        shown,
                        px + 7,
                        ry + (row_h - vh) / 2,
                        MenuFont::Arial,
                        14,
                        true,
                        text_col,
                        None,
                    );
                }
            }
        }

        // 5. Footer text & dynamic scroll indicators (`<KEY> TOGGLE • DX12` / `R1 + ◀ TOGGLE` left, `<idx> / <total>` right).
        let use_ps = state_use_playstation_glyphs(state);
        let foot = compute_modern_footer_layout(
            &mut self.text,
            menu_x,
            menu_w,
            cfg.open_key_vk,
            state.using_controller,
            use_ps,
            state.current_op,
            total,
        );
        self.text.draw(
            &mut self.canvas,
            &foot.badge_text,
            foot.badge_x,
            footer_y + (footer_h - foot.badge_h) / 2,
            MenuFont::Arial,
            13,
            true,
            pal.foot_text,
            None,
        );

        if let Some(fcx) = foot.scroll_arrows_cx {
            let fcy = footer_y as f32 + footer_h as f32 * 0.5;
            self.canvas.draw_scroll_arrows(fcx, fcy, pal.foot_text);
        }

        self.text.draw(
            &mut self.canvas,
            &foot.count_text,
            foot.count_x,
            footer_y + (footer_h - foot.count_h) / 2,
            MenuFont::Arial,
            14,
            true,
            pal.foot_text,
            None,
        );

        // 6. Outer glow border already rendered inside static card chrome above.

        // 7. Matching rounded Description Bar below footer (when enabled).
        if cfg.show_description_bar
            && let Some(sel) = selected_item
            && !sel.description.is_empty()
        {
            let desc_y = footer_y + footer_h + 8;
            let max_desc_w = menu_w - 30;
            let desc_tr = crate::i18n::tr(&sel.description);
            let lines = wrap_text(&mut self.text, &desc_tr, MenuFont::Arial, 15, max_desc_w);
            let desc_h = 16 + (lines.len() as i32) * 19;
            self.canvas
                .draw_soft_shadow(menu_x, desc_y, menu_w, desc_h, 10.0, 0, 6, 12.0, 120);
            self.canvas
                .fill_rounded_rect(menu_x, desc_y, menu_w, desc_h, 10.0, pal.body_bg);
            self.canvas.fill_rounded_rect(
                menu_x + 8,
                desc_y + 8,
                3,
                desc_h - 16,
                1.5,
                pal.border,
            );
            self.canvas.stroke_rounded_rect(
                menu_x,
                desc_y,
                menu_w,
                desc_h,
                10.0,
                10.0,
                10.0,
                10.0,
                1.2,
                Rgba::new(pal.border.r, pal.border.g, pal.border.b, 130),
            );
            for (li, line) in lines.iter().enumerate() {
                self.text.draw(
                    &mut self.canvas,
                    line,
                    menu_x + 18,
                    desc_y + 8 + (li as i32) * 19,
                    MenuFont::Arial,
                    15,
                    false,
                    Rgba::new(226, 234, 244, 245),
                    None,
                );
            }
        }

        // 8. Matching rounded Colour Preview Swatch OR Studio Preview Card beside the menu.
        if let Some(sel) = selected_item
            && let Some(prev) = sel.preview_colour
        {
            let sw = 192i32;
            let sh = 96i32;
            let sx = if menu_x + menu_w + sw + 32 < CANVAS_W as i32 {
                menu_x + menu_w + 20
            } else {
                (menu_x - sw - 20).max(12)
            };
            let sy = selected_row_y.clamp(header_y, CANVAS_H as i32 - sh - 24);
            self.canvas
                .draw_soft_shadow(sx - 6, sy - 6, sw + 12, sh + 12, 12.0, 0, 8, 14.0, 135);
            self.canvas
                .fill_rounded_rect(sx - 6, sy - 6, sw + 12, sh + 12, 12.0, pal.body_bg);
            self.canvas.fill_rounded_rect(
                sx,
                sy,
                sw,
                sh,
                8.0,
                Rgba::new(prev.r, prev.g, prev.b, 255),
            );
            self.canvas.stroke_rounded_rect(
                sx - 6,
                sy - 6,
                sw + 12,
                sh + 12,
                12.0,
                12.0,
                12.0,
                12.0,
                1.4,
                pal.border,
            );
        } else if cfg.show_previews
            && let Some(sel) = selected_item
            && let Some(spec) = sel.preview_spec.as_ref()
        {
            self.draw_preview_card(state, spec, menu_x, header_y, menu_w);
        }
    }

    /// Renders the clickable animated Magnifying Glass Search Button inside the Menyoo header
    /// (both Modern Revamp & Classic UI) using exact `state.header_search_button_rect()` coordinates:
    /// - Frosted circular glass pill (`r = 17 px`) with smooth hover brighten & accent rim glow.
    /// - Custom analytical SDF Magnifying Glass with hover scale (`1.0 -> 1.14x`), `-12°` tilt,
    ///   specular lens glint, and crisp shadow contrast across all 16 themes.
    /// - Expanding quadratic-fade click ripple halo (`17 -> 33 px` over `0.38s`) + spring bounce.
    /// - Subtle diagonal welcome glint shimmer (`0.85s` on menu open) + compact hover `"Ctrl+F"` pill.
    fn draw_header_search_button(
        &mut self,
        state: &MenyooState,
        visible_rows: usize,
        accent: Rgba,
        is_modern: bool,
        now: Instant,
    ) {
        let (bx, by, bw, bh) = state.header_search_button_rect_for(visible_rows);
        if bw <= 0 || bh <= 0 {
            return;
        }
        let cx = bx as f32 + (bw as f32) * 0.5;
        let cy = by as f32 + (bh as f32) * 0.5;
        let r = ((bw.min(bh) as f32) * 0.5).max(12.0);

        let raw_t = state.search_btn_hover_t.clamp(0.0, 1.0);
        // Smooth cubic ease-out for silky hover feel.
        let hover_t = 1.0 - (1.0 - raw_t).powi(3);

        // 1. Expanding click ripple halo (`r = 17 -> 33 px` over 0.38s) + tactile press bounce.
        let mut click_kick = 0.0f32;
        if let Some(click_at) = state.search_btn_click_at {
            let age = now.saturating_duration_since(click_at).as_secs_f32();
            if age < 0.38 {
                let t = (age / 0.38).clamp(0.0, 1.0);
                let ease = 1.0 - (1.0 - t) * (1.0 - t);
                let ripple_r = r + 16.0 * ease;
                let ripple_a = ((1.0 - t) * (1.0 - t) * 215.0).clamp(0.0, 255.0) as u8;
                if ripple_a > 2 {
                    self.canvas.stroke_circle(
                        cx,
                        cy,
                        ripple_r,
                        2.3 - 1.1 * t,
                        Rgba::new(accent.r, accent.g, accent.b, ripple_a),
                    );
                }
            }
            if age < 0.24 {
                click_kick = ((age / 0.24) * std::f32::consts::PI).sin() * 0.14;
            }
        }

        // 2. Frosted circular glass pill + ambient drop shadow + subtle rim glow.
        let shadow_a = (72.0 + 48.0 * hover_t) as u8;
        self.canvas
            .fill_circle(cx, cy + 1.8, r + 0.8, Rgba::new(0, 0, 0, shadow_a));
        let base_glass = if is_modern {
            Rgba::new(10, 16, 28, 148)
        } else {
            Rgba::new(8, 12, 22, 162)
        };
        let hover_glass = Rgba::new(
            ((f32::from(base_glass.r) * 0.72) + (f32::from(accent.r) * 0.28)).min(255.0) as u8,
            ((f32::from(base_glass.g) * 0.72) + (f32::from(accent.g) * 0.28)).min(255.0) as u8,
            ((f32::from(base_glass.b) * 0.72) + (f32::from(accent.b) * 0.28)).min(255.0) as u8,
            212,
        );
        let fill_col = mix_rgba(
            base_glass,
            hover_glass,
            hover_t,
            (f32::from(base_glass.a) + (218.0 - f32::from(base_glass.a)) * hover_t) as u8,
        );
        self.canvas.fill_circle(cx, cy, r, fill_col);

        // 3. Welcome diagonal glass glint shimmer (`0.85s` sweep on menu open) clipped strictly inside `r`.
        if let Some(glint_at) = state.search_btn_glint_at {
            let age = now.saturating_duration_since(glint_at).as_secs_f32();
            if age < 0.85 {
                let p = (age / 0.85).clamp(0.0, 1.0);
                // Sweep diagonal coordinate from -1.45 -> +1.45 across the glass circle.
                let sweep = -1.45 + 2.90 * p;
                let env = (p * std::f32::consts::PI).sin().max(0.0);
                let x0 = (cx - r).floor().max(0.0) as i32;
                let y0 = (cy - r).floor().max(0.0) as i32;
                let x1 = (cx + r).ceil().min(CANVAS_W as f32 - 1.0) as i32;
                let y1 = (cy + r).ceil().min(CANVAS_H as f32 - 1.0) as i32;
                self.canvas.mark_dirty(x0, y0, x1 + 1, y1 + 1);
                let r_in = r - 0.8;
                let r_in_sq = r_in * r_in;
                for py in y0..=y1 {
                    let dy = py as f32 + 0.5 - cy;
                    let dy_sq = dy * dy;
                    let v = dy / r;
                    for px in x0..=x1 {
                        let dx = px as f32 + 0.5 - cx;
                        if dx * dx + dy_sq > r_in_sq {
                            continue;
                        }
                        let u = dx / r;
                        let d_band = (u * 0.78 + v * 0.62) - sweep;
                        let sheen = (-d_band * d_band * 12.0).exp() * env * 0.58;
                        if sheen > 0.015 {
                            self.canvas
                                .blend_px(px, py, 255, 255, 255, (sheen * 255.0) as u8);
                        }
                    }
                }
            }
        }

        let idle_rim = Rgba::new(255, 255, 255, 118);
        let hot_rim = Rgba::new(
            ((u16::from(accent.r) * 3 + 255) / 4) as u8,
            ((u16::from(accent.g) * 3 + 255) / 4) as u8,
            ((u16::from(accent.b) * 3 + 255) / 4) as u8,
            245,
        );
        let rim_col = mix_rgba(idle_rim, hot_rim, hover_t, (118.0 + 127.0 * hover_t) as u8);
        self.canvas
            .stroke_circle(cx, cy, r - 0.6, 1.2 + 0.65 * hover_t, rim_col);

        // 4. Analytical anti-aliased SDF Magnifying Glass (`scale = 1.0 + 0.14*hover - click_kick`, `-12°*hover`).
        let scale = (1.0 + 0.14 * hover_t - click_kick).clamp(0.82, 1.20);
        let inv_scale = 1.0 / scale;
        let theta = -12.0f32.to_radians() * hover_t;
        let cos_t = theta.cos();
        let sin_t = theta.sin();

        let icon_r = r - 1.5;
        let x0 = (cx - icon_r).floor().max(0.0) as i32;
        let y0 = (cy - icon_r).floor().max(0.0) as i32;
        let x1 = (cx + icon_r).ceil().min(CANVAS_W as f32 - 1.0) as i32;
        let y1 = (cy + icon_r).ceil().min(CANVAS_H as f32 - 1.0) as i32;
        self.canvas.mark_dirty(x0, y0, x1 + 1, y1 + 1);

        let icon_col = mix_rgba(
            Rgba::new(236, 244, 255, 240),
            Rgba::new(255, 255, 255, 255),
            hover_t,
            255,
        );
        let lens_a = (26.0 + 36.0 * hover_t) as u8;
        for py in y0..=y1 {
            let dy = py as f32 + 0.5 - cy;
            for px in x0..=x1 {
                let dx = px as f32 + 0.5 - cx;
                // Rotate + inverse-scale into canonical magnifying-glass space.
                let lx = (dx * cos_t + dy * sin_t) * inv_scale;
                let ly = (-dx * sin_t + dy * cos_t) * inv_scale;

                // Subtle ice-tinted glass fill inside the lens circle.
                let lens_d = sd_circle(lx, ly, -1.65, -1.65, 4.35) * scale;
                let lens_cov = (0.5 - lens_d).clamp(0.0, 1.0);
                if lens_cov > 0.0 {
                    self.canvas.blend_px(
                        px,
                        py,
                        180,
                        235,
                        255,
                        (f32::from(lens_a) * lens_cov) as u8,
                    );
                }

                // Soft 1px vertical drop shadow for legibility on bright themes.
                let slx = (dx * cos_t + (dy - 1.0) * sin_t) * inv_scale;
                let sly = (-dx * sin_t + (dy - 1.0) * cos_t) * inv_scale;
                let sh_ring = sd_ring(slx, sly, -1.65, -1.65, 5.1, 1.15);
                let sh_handle = sd_seg(slx, sly, 2.0, 2.0, 6.65, 6.65, 1.45);
                let sh_cov = (0.6 - sh_ring.min(sh_handle) * scale).clamp(0.0, 1.0);
                if sh_cov > 0.0 {
                    self.canvas
                        .blend_px(px, py, 0, 0, 0, (115.0 * sh_cov) as u8);
                }

                // Main magnifying-glass ring + angled handle + specular lens highlight dot.
                let ring = sd_ring(lx, ly, -1.65, -1.65, 5.1, 1.15);
                let handle = sd_seg(lx, ly, 2.0, 2.0, 6.65, 6.65, 1.45);
                let body_cov = (0.55 - ring.min(handle) * scale).clamp(0.0, 1.0);
                if body_cov > 0.0 {
                    self.canvas.blend_px(
                        px,
                        py,
                        icon_col.r,
                        icon_col.g,
                        icon_col.b,
                        (f32::from(icon_col.a) * body_cov) as u8,
                    );
                }
                let spec_d = sd_circle(lx, ly, -3.55, -3.55, 1.05) * scale;
                let spec_cov = (0.5 - spec_d).clamp(0.0, 1.0);
                if spec_cov > 0.0 {
                    self.canvas
                        .blend_px(px, py, 255, 255, 255, (210.0 * spec_cov) as u8);
                }
            }
        }

        // 5. Smooth hover `"Ctrl+F"` badge sliding cleanly below the icon (inside header banner!).
        if hover_t > 0.15 {
            let fade = ((hover_t - 0.15) / 0.85).clamp(0.0, 1.0);
            let lbl = "Ctrl+F";
            let (tw, th) = self.text.measure(lbl, MenuFont::Caps, 10, true);
            let pill_w = tw + 12;
            let pill_h = (th + 4).max(16);
            let pill_x = (bx + bw - pill_w).max(bx - 16);
            let slide_y = ((1.0 - fade) * 4.0).round() as i32;
            let pill_y = by + bh + 3 - slide_y;
            let bg_a = (205.0 * fade) as u8;
            let rim_a = (195.0 * fade) as u8;
            let txt_a = (248.0 * fade) as u8;
            self.canvas.fill_rounded_rect(
                pill_x,
                pill_y,
                pill_w,
                pill_h,
                (pill_h as f32) * 0.5,
                Rgba::new(8, 13, 24, bg_a),
            );
            self.canvas.stroke_rounded_rect(
                pill_x,
                pill_y,
                pill_w,
                pill_h,
                (pill_h as f32) * 0.5,
                (pill_h as f32) * 0.5,
                (pill_h as f32) * 0.5,
                (pill_h as f32) * 0.5,
                1.0,
                Rgba::new(accent.r, accent.g, accent.b, rim_a),
            );
            let txt_col = Rgba::new(242, 248, 255, txt_a);
            if fade < 0.99 {
                self.text.draw_volatile(
                    &mut self.canvas,
                    lbl,
                    pill_x + 6,
                    pill_y + (pill_h - th) / 2,
                    MenuFont::Caps,
                    10,
                    true,
                    txt_col,
                    None,
                );
            } else {
                self.text.draw(
                    &mut self.canvas,
                    lbl,
                    pill_x + 6,
                    pill_y + (pill_h - th) / 2,
                    MenuFont::Caps,
                    10,
                    true,
                    txt_col,
                    None,
                );
            }
        }
    }

    /// Floating studio / live-snapshot PNG preview card beside the main menu panel
    /// for Vehicles, Weapons, Peds, Props, and Weathers (`menyooStuff/Previews/*/*.png`).
    fn draw_preview_card(
        &mut self,
        state: &MenyooState,
        spec: &PreviewSpec,
        menu_x: i32,
        header_y: i32,
        menu_w: i32,
    ) {
        let cfg = &state.cfg;
        let card_w = PREVIEW_W as i32 + 20;
        let card_h = 34 + PREVIEW_H as i32 + 54;
        let cx = if menu_x + menu_w + card_w + 28 < CANVAS_W as i32 {
            menu_x + menu_w + 18
        } else {
            (menu_x - card_w - 18).max(12)
        };
        let cy = header_y.clamp(24, CANVAS_H as i32 - card_h - 68);

        if cfg.modern_ui {
            let pal = derive_modern_palette(cfg);
            let r = 12.0f32;
            let card_h = card_h + 6;
            let cy = header_y.clamp(24, CANVAS_H as i32 - card_h - 68);
            self.canvas
                .draw_soft_shadow(cx, cy, card_w, card_h, r, 0, 10, 16.0, 150);
            self.canvas
                .fill_rounded_rect(cx, cy, card_w, card_h, r, pal.body_bg);
            // Subtle top-rounded tinted glass header band flush with the 12px card radius
            let hdr_h = 34i32;
            let hdr_top = mix_rgba(pal.body_bg, pal.head_top, 0.24, 240);
            let hdr_bot = mix_rgba(pal.body_bg, pal.head_bot, 0.10, 238);
            self.canvas.fill_rounded_gradient(
                cx, cy, card_w, hdr_h, r, r, 0.0, 0.0, hdr_top, hdr_bot, true,
            );
            self.canvas.fill_rect(
                cx + 2,
                cy + hdr_h - 1,
                card_w - 4,
                1,
                Rgba::new(255, 255, 255, 34),
            );

            // Header bar: kind label left + rounded category badge pill right
            let hdr = spec.kind.header_label();
            let (_, hh) = self.text.measure(hdr, MenuFont::Arial, 12, true);
            self.text.draw(
                &mut self.canvas,
                hdr,
                cx + 12,
                cy + (hdr_h - hh) / 2,
                MenuFont::Arial,
                12,
                true,
                pal.break_text,
                None,
            );
            if !spec.badge.is_empty() {
                let badge_shown = fit_text_ellipsis(
                    &mut self.text,
                    &spec.badge,
                    MenuFont::Arial,
                    11,
                    true,
                    120,
                );
                let (bw, bh) = self.text.measure(&badge_shown, MenuFont::Arial, 11, true);
                let pill_w = (bw + 14).min(134);
                let pill_h = (bh + 6).max(18);
                let px = cx + card_w - pill_w - 10;
                let py = cy + (hdr_h - pill_h) / 2;
                self.canvas.fill_rounded_rect(
                    px,
                    py,
                    pill_w,
                    pill_h,
                    (pill_h as f32) * 0.5,
                    Rgba::new(255, 255, 255, 22),
                );
                self.canvas.stroke_rounded_rect(
                    px,
                    py,
                    pill_w,
                    pill_h,
                    (pill_h as f32) * 0.5,
                    (pill_h as f32) * 0.5,
                    (pill_h as f32) * 0.5,
                    (pill_h as f32) * 0.5,
                    1.0,
                    Rgba::new(pal.border.r, pal.border.g, pal.border.b, 145),
                );
                self.text.draw(
                    &mut self.canvas,
                    &badge_shown,
                    px + 7,
                    py + (pill_h - bh) / 2,
                    MenuFont::Arial,
                    11,
                    true,
                    Rgba::new(245, 250, 255, 250),
                    None,
                );
            }

            // Rounded 320x180 PNG artwork frame
            let ix = cx + 10;
            let iy = cy + 42;
            if let Some(px) = self.previews.resolve(&state.stuff_dir, spec) {
                self.canvas
                    .blit_argb_rounded(ix, iy, PREVIEW_W, PREVIEW_H, 8.0, px);
            } else {
                self.canvas.fill_rounded_gradient(
                    ix,
                    iy,
                    PREVIEW_W as i32,
                    PREVIEW_H as i32,
                    8.0,
                    8.0,
                    8.0,
                    8.0,
                    Rgba::new(26, 34, 52, 255),
                    Rgba::new(14, 19, 32, 255),
                    true,
                );
            }
            self.canvas.stroke_rounded_rect(
                ix,
                iy,
                PREVIEW_W as i32,
                PREVIEW_H as i32,
                8.0,
                8.0,
                8.0,
                8.0,
                1.0,
                Rgba::new(255, 255, 255, 45),
            );

            // Bottom caption strip: clean modern typography
            let max_text_w = card_w - 24;
            let title = fit_text_ellipsis(
                &mut self.text,
                &spec.title,
                MenuFont::Arial,
                18,
                true,
                max_text_w,
            );
            self.text.draw(
                &mut self.canvas,
                &title,
                cx + 12,
                iy + PREVIEW_H as i32 + 6,
                MenuFont::Arial,
                18,
                true,
                Rgba::new(248, 250, 252, 255),
                None,
            );
            let sub = fit_text_ellipsis(
                &mut self.text,
                &spec.subtitle,
                MenuFont::Arial,
                13,
                false,
                max_text_w,
            );
            self.text.draw(
                &mut self.canvas,
                &sub,
                cx + 12,
                iy + PREVIEW_H as i32 + 28,
                MenuFont::Arial,
                13,
                false,
                pal.break_text,
                None,
            );

            // Outer glowing theme border
            self.canvas.stroke_rounded_rect(
                cx, cy, card_w, card_h, r, r, r, r, 1.5, pal.border,
            );
            return;
        }

        // Outer soft shadow & translucent dark glass frame
        self.canvas
            .fill_rect(cx - 3, cy - 3, card_w + 6, card_h + 6, Rgba::new(0, 0, 0, 165));
        self.canvas
            .fill_rect(cx, cy, card_w, card_h, Rgba::new(10, 12, 18, 228));
        self.canvas.fill_rect(cx, cy, card_w, 3, cfg.titlebox);
        self.canvas
            .fill_rect(cx, cy + card_h - 2, card_w, 2, cfg.accent);

        // Header bar: kind label left + category badge pill right
        let hdr = spec.kind.header_label();
        self.text.draw(
            &mut self.canvas,
            hdr,
            cx + 11,
            cy + 10,
            MenuFont::Caps,
            13,
            true,
            Rgba::new(210, 224, 240, 240),
            None,
        );
        if !spec.badge.is_empty() {
            let badge_shown = fit_text_ellipsis(
                &mut self.text,
                &spec.badge,
                MenuFont::Caps,
                12,
                true,
                116,
            );
            let (bw, _) = self.text.measure(&badge_shown, MenuFont::Caps, 12, true);
            let pill_w = (bw + 14).min(130);
            let px = cx + card_w - pill_w - 10;
            self.canvas
                .fill_rect(px, cy + 7, pill_w, 20, Rgba::new(255, 255, 255, 22));
            self.canvas.fill_rect(px, cy + 25, pill_w, 2, cfg.accent);
            self.text.draw(
                &mut self.canvas,
                &badge_shown,
                px + 7,
                cy + 10,
                MenuFont::Caps,
                12,
                true,
                Rgba::new(245, 250, 255, 250),
                None,
            );
        }

        // 320x180 PNG artwork frame
        let ix = cx + 10;
        let iy = cy + 34;
        self.canvas.fill_rect(
            ix - 1,
            iy - 1,
            PREVIEW_W as i32 + 2,
            PREVIEW_H as i32 + 2,
            Rgba::new(255, 255, 255, 42),
        );
        if let Some(px) = self.previews.resolve(&state.stuff_dir, spec) {
            self.canvas
                .blit_argb_opaque(ix, iy, PREVIEW_W, PREVIEW_H, px);
        } else {
            self.canvas.fill_gradient_nav(
                ix,
                iy,
                PREVIEW_W as i32,
                PREVIEW_H as i32,
                Rgba::new(24, 30, 44, 255),
                true,
            );
        }

        // Bottom caption strip: title + subtitle
        let max_text_w = card_w - 22;
        let title = fit_text_ellipsis(
            &mut self.text,
            &spec.title,
            MenuFont::Impact,
            20,
            true,
            max_text_w,
        );
        self.text.draw(
            &mut self.canvas,
            &title,
            cx + 11,
            iy + PREVIEW_H as i32 + 7,
            MenuFont::Impact,
            20,
            true,
            Rgba::new(255, 255, 255, 255),
            Some((Rgba::new(0, 0, 0, 180), 1)),
        );
        let sub = fit_text_ellipsis(
            &mut self.text,
            &spec.subtitle,
            MenuFont::Arial,
            14,
            false,
            max_text_w,
        );
        self.text.draw(
            &mut self.canvas,
            &sub,
            cx + 11,
            iy + PREVIEW_H as i32 + 31,
            MenuFont::Arial,
            14,
            false,
            Rgba::new(178, 224, 245, 235),
            None,
        );
    }

    /// Classic GTA V `THEFEED` bottom-left feed notifications (`Game::Print::PrintBottomLeft`).
    fn draw_toasts(&mut self, state: &MenyooState, now: Instant) {
        let card_w = 348i32;
        // Keep toasts clear of the menu panel/footer while Menyoo is open; classic bottom-left when closed.
        let (base_x, mut cur_y) = if state.is_open {
            (CANVAS_W as i32 - card_w - 34, CANVAS_H as i32 - 86)
        } else {
            (34i32, CANVAS_H as i32 - 224)
        };

        for toast in state.toasts.iter().rev() {
            let alpha = toast.alpha(now);
            if alpha <= 0.01 {
                continue;
            }
            let a_bg = (182.0 * alpha) as u8;
            let a_fg = (255.0 * alpha) as u8;

            let text_pad_x = if state.cfg.modern_ui { 18 } else { 11 };
            let lines = wrap_text(
                &mut self.text,
                &toast.body,
                MenuFont::Arial,
                16,
                card_w - text_pad_x - 12,
            );
            let has_header = !toast.sender.is_empty();
            let card_h = if has_header {
                34 + (lines.len() as i32) * 19
            } else {
                16 + (lines.len() as i32) * 19
            };
            let top_y = cur_y - card_h;

            if state.cfg.modern_ui {
                let pal = derive_modern_palette(&state.cfg);
                let glass = Rgba::new(
                    pal.body_bg.r,
                    pal.body_bg.g,
                    pal.body_bg.b,
                    (f32::from(pal.body_bg.a) * alpha) as u8,
                );
                let accent_bar = Rgba::new(
                    pal.border.r,
                    pal.border.g,
                    pal.border.b,
                    (235.0 * alpha) as u8,
                );
                let rim = Rgba::new(
                    pal.border.r,
                    pal.border.g,
                    pal.border.b,
                    (130.0 * alpha) as u8,
                );
                self.canvas.draw_soft_shadow(
                    base_x,
                    top_y,
                    card_w,
                    card_h,
                    10.0,
                    0,
                    6,
                    12.0,
                    (125.0 * alpha) as u8,
                );
                self.canvas
                    .fill_rounded_rect(base_x, top_y, card_w, card_h, 10.0, glass);
                self.canvas.fill_rounded_rect(
                    base_x + 8,
                    top_y + 8,
                    3,
                    card_h - 16,
                    1.5,
                    accent_bar,
                );
                self.canvas.stroke_rounded_rect(
                    base_x, top_y, card_w, card_h, 10.0, 10.0, 10.0, 10.0, 1.2, rim,
                );
            } else {
                // Authentic GTA V THEFEED dark translucent charcoal card (zero neon sidebars!)
                self.canvas
                    .fill_rect(base_x, top_y, card_w, card_h, Rgba::new(0, 0, 0, a_bg));
                self.canvas.fill_rect(
                    base_x,
                    top_y,
                    card_w,
                    1,
                    Rgba::new(255, 255, 255, (32.0 * alpha) as u8),
                );
            }

            let body_y = if has_header {
                let hdr = compute_toast_header_layout(
                    &mut self.text,
                    base_x,
                    card_w,
                    text_pad_x,
                    &toast.sender,
                    &toast.subtitle,
                );
                if !hdr.sender_text.is_empty() {
                    self.text.draw(
                        &mut self.canvas,
                        &hdr.sender_text,
                        hdr.sender_x,
                        top_y + 7,
                        MenuFont::Arial,
                        16,
                        true,
                        Rgba::new(255, 255, 255, a_fg),
                        None,
                    );
                }
                if let Some((sub_text, sub_x)) = hdr.subtitle {
                    self.text.draw(
                        &mut self.canvas,
                        &sub_text,
                        sub_x,
                        top_y + 8,
                        MenuFont::Arial,
                        14,
                        false,
                        Rgba::new(93, 182, 229, a_fg),
                        None,
                    );
                }
                top_y + 28
            } else {
                top_y + 8
            };

            for (li, line) in lines.iter().enumerate() {
                self.text.draw(
                    &mut self.canvas,
                    line,
                    base_x + text_pad_x,
                    body_y + (li as i32) * 19,
                    MenuFont::Arial,
                    16,
                    false,
                    Rgba::new(236, 236, 236, a_fg),
                    None,
                );
            }
            cur_y = top_y - 8;
        }
    }

    /// Authentic GTA V bottom-right `instructional_buttons` bar (`Menu::set_opened_IB` & `draw_IB`),
    /// automatically rendering PlayStation (PS5 DualSense) analytical vector glyphs or Xbox / KB+M badges.
    fn draw_instructional_buttons(&mut self, state: &MenyooState, items: &[MenuItem]) {
        enum PromptBadge<'a> {
            Xbox(&'a str, Rgba),
            Ps(PsGlyph),
            Pill(&'a str),
        }

        let bar_h = 34i32;
        let bar_y = CANVAS_H as i32 - 52;
        let back_lbl = if state.current_sub == SubmenuId::MainMenu {
            "Exit"
        } else {
            "Back"
        };
        let total = items.len();
        let on_slider = items
            .get(state.current_op)
            .is_some_and(|i| matches!(i.right, ItemRight::Slider { adjustable: true, .. }));
        let use_ps = state_use_playstation_glyphs(state);

        let pairs: Vec<(&str, PromptBadge<'_>)> = if state.using_controller {
            if use_ps {
                let mut v = vec![(back_lbl, PromptBadge::Ps(PsGlyph::Circle))];
                if on_slider {
                    v.push(("Adjust", PromptBadge::Pill("◄ ►")));
                } else {
                    v.push(("Select", PromptBadge::Ps(PsGlyph::Cross)));
                }
                if total > MENU_MAXOP {
                    v.push(("Page", PromptBadge::Pill("L1 / R1")));
                }
                if state.current_sub == SubmenuId::MainMenu {
                    v.push(("Toggle", PromptBadge::Pill("R1 + ◀")));
                }
                v
            } else {
                let mut v = vec![(
                    back_lbl,
                    PromptBadge::Xbox("B", Rgba::new(224, 50, 50, 255)),
                )];
                if on_slider {
                    v.push(("Adjust", PromptBadge::Pill("◄ ►")));
                } else {
                    v.push((
                        "Select",
                        PromptBadge::Xbox("A", Rgba::new(114, 204, 114, 255)),
                    ));
                }
                if total > MENU_MAXOP {
                    v.push(("Page", PromptBadge::Pill("LB / RB")));
                }
                if state.current_sub == SubmenuId::MainMenu {
                    v.push(("Toggle", PromptBadge::Pill("RB + ◀")));
                }
                v
            }
        } else {
            let mut v = vec![(back_lbl, PromptBadge::Pill("BKSP"))];
            if on_slider {
                v.push(("Adjust", PromptBadge::Pill("◄ ►")));
            } else {
                v.push(("Select", PromptBadge::Pill("ENTER")));
            }
            v
        };

        let mut total_w = 18i32;
        for (lbl, badge) in &pairs {
            let tr_lbl = crate::i18n::tr(lbl);
            let (lw, _) = self.text.measure(&tr_lbl, MenuFont::Arial, 16, false);
            let kw = match badge {
                PromptBadge::Xbox(_, _) | PromptBadge::Ps(_) => 24,
                PromptBadge::Pill(key) => self.text.measure(key, MenuFont::Caps, 13, true).0 + 14,
            };
            total_w += lw + kw + 22;
        }

        // Offset cleanly left of native bottom-right game prompts!
        let bar_x = (CANVAS_W as i32 - total_w - 220).max(24);
        if state.cfg.modern_ui {
            let pal = derive_modern_palette(&state.cfg);
            self.canvas
                .draw_soft_shadow(bar_x, bar_y, total_w, bar_h, 10.0, 0, 5, 10.0, 110);
            self.canvas
                .fill_rounded_rect(bar_x, bar_y, total_w, bar_h, 10.0, pal.body_bg);
            self.canvas.stroke_rounded_rect(
                bar_x,
                bar_y,
                total_w,
                bar_h,
                10.0,
                10.0,
                10.0,
                10.0,
                1.2,
                Rgba::new(pal.border.r, pal.border.g, pal.border.b, 135),
            );
        } else {
            // Exact `Menu.cpp` line 829: `RGBA(0, 0, 0, 80)` subtle dark strip!
            self.canvas
                .fill_rect(bar_x, bar_y, total_w, bar_h, Rgba::new(0, 0, 0, 108));
        }

        let mut cx = bar_x + 12;
        for (lbl, badge) in pairs {
            let tr_lbl = crate::i18n::tr(lbl);
            let (lw, lh) = self.text.measure(&tr_lbl, MenuFont::Arial, 16, false);
            self.text.draw(
                &mut self.canvas,
                &tr_lbl,
                cx,
                bar_y + (bar_h - lh) / 2,
                MenuFont::Arial,
                16,
                false,
                Rgba::new(242, 242, 242, 245),
                None,
            );
            cx += lw + 8;

            match badge {
                PromptBadge::Xbox(key, col) => {
                    self.canvas
                        .fill_circle((cx + 11) as f32, (bar_y + bar_h / 2) as f32, 11.0, col);
                    let (kw, kh) = self.text.measure(key, MenuFont::Arial, 14, true);
                    self.text.draw(
                        &mut self.canvas,
                        key,
                        cx + 11 - kw / 2,
                        bar_y + (bar_h - kh) / 2,
                        MenuFont::Arial,
                        14,
                        true,
                        Rgba::new(10, 10, 14, 255),
                        None,
                    );
                    cx += 34;
                }
                PromptBadge::Ps(glyph) => {
                    self.canvas
                        .draw_ps_button((cx + 11) as f32, (bar_y + bar_h / 2) as f32, glyph);
                    cx += 34;
                }
                PromptBadge::Pill(key) => {
                    let (kw, kh) = self.text.measure(key, MenuFont::Caps, 13, true);
                    let bw = kw + 12;
                    if state.cfg.modern_ui {
                        self.canvas.fill_rounded_rect(
                            cx,
                            bar_y + 6,
                            bw,
                            bar_h - 12,
                            5.0,
                            Rgba::new(241, 245, 249, 240),
                        );
                    } else {
                        self.canvas.fill_rect(
                            cx,
                            bar_y + 6,
                            bw,
                            bar_h - 12,
                            Rgba::new(242, 242, 242, 235),
                        );
                    }
                    self.text.draw(
                        &mut self.canvas,
                        key,
                        cx + 6,
                        bar_y + (bar_h - kh) / 2,
                        MenuFont::Caps,
                        13,
                        true,
                        Rgba::new(10, 10, 14, 255),
                        None,
                    );
                    cx += bw + 16;
                }
            }
        }
    }

    /// Cheeky Session Status Counter HUD badge (opt-in inside Misc -> Studio Presets!).
    fn draw_uptime_badge(&mut self, state: &MenyooState, phase: f32) {
        let messages = [
            "MENYOO DX12 FOR GTA  |  PURE RUST OVERLAY",
            "DIRECTX 12 SWAPCHAIN OVERLAY  |  PRESS F7 TO TOGGLE",
            "0.00ms GPU OVERHEAD WHEN CLOSED  |  16 BUILT-IN THEMES",
            "3D OBJECT SPOONER  •  18 FUN GUNS  •  SCHEMA v12.0",
        ];
        let idx = ((phase as usize) / 6) % messages.len();
        let text = if state.geofence_alert_mode {
            "BOUNDARY MONITOR: ACTIVE  |  STAY INSIDE ZONE"
        } else {
            messages[idx]
        };
        let (tw, th) = self.text.measure(text, MenuFont::Arial, 15, true);
        let bw = tw + 22;
        let bh = th + 10;
        let bx = (CANVAS_W as i32 - bw) / 2;
        let by = CANVAS_H as i32 - 50;
        self.canvas
            .fill_rect(bx, by, bw, bh, Rgba::new(0, 0, 0, 165));
        let bar_col = if state.geofence_alert_mode && ((phase * 3.0) as u32) % 2 == 0 {
            Rgba::new(255, 72, 72, 255)
        } else {
            state.cfg.titlebox
        };
        self.canvas.fill_rect(bx, by + bh - 2, bw, 2, bar_col);
        self.text.draw(
            &mut self.canvas,
            text,
            bx + 11,
            by + 5,
            MenuFont::Arial,
            15,
            true,
            Rgba::new(240, 244, 250, 245),
            None,
        );
    }

    fn draw_top_right_hud(&mut self, state: &MenyooState) {
        // Start cleanly below GTA's native top-right Wanted Stars + Cash/Bank HUD stack (`y = 24..156`)!
        let mut y = 168i32;
        let right = CANVAS_W as i32 - 32;
        let snap = crate::host_bridge::latest_perf();

        if state.cfg.display_fps {
            let is_live = snap.fps > 0.05;
            let text = if is_live {
                format!("{:.1} FPS  ({:.1} ms)", snap.fps, snap.frame_ms)
            } else {
                "MENYOO DX12  •  READY".to_owned()
            };
            let (w, h) = if is_live {
                self.text.measure_volatile(&text, MenuFont::Impact, 26, true)
            } else {
                self.text.measure(&text, MenuFont::Impact, 26, true)
            };
            let bx = (right - w - 22).max(8);
            self.canvas
                .fill_rect(bx, y - 4, w + 22, h + 10, Rgba::new(8, 10, 16, 175));
            if is_live {
                self.text.draw_volatile(
                    &mut self.canvas,
                    &text,
                    bx + 11,
                    y,
                    MenuFont::Impact,
                    26,
                    true,
                    Rgba::new(112, 255, 145, 255),
                    Some((Rgba::new(0, 0, 0, 210), 1)),
                );
            } else {
                self.text.draw(
                    &mut self.canvas,
                    &text,
                    bx + 11,
                    y,
                    MenuFont::Impact,
                    26,
                    true,
                    Rgba::new(112, 255, 145, 255),
                    Some((Rgba::new(0, 0, 0, 210), 1)),
                );
            }
            y += h + 16;
        }

        if state.cfg.display_telemetry {
            let line = if snap.draws > 0 || snap.card_busy_pct > 0.0 {
                format!(
                    "DRAWS {:.0}  |  GPU {:.0}%  |  VRAM {:.1}/{:.1} GB  |  RAM {:.1} GB",
                    snap.draws,
                    snap.card_busy_pct,
                    snap.vram_used_mb as f64 / 1024.0,
                    snap.vram_budget_mb as f64 / 1024.0,
                    snap.ram_ws_mb as f64 / 1024.0,
                )
            } else {
                format!(
                    "FPS {:.1} ({:.1} ms)  |  VRAM {:.1}/{:.1} GB  |  RAM {:.1} GB",
                    snap.fps,
                    snap.frame_ms,
                    snap.vram_used_mb as f64 / 1024.0,
                    snap.vram_budget_mb as f64 / 1024.0,
                    snap.ram_ws_mb as f64 / 1024.0,
                )
            };
            let (w, h) = self.text.measure_volatile(&line, MenuFont::Arial, 17, true);
            let bx = (right - w - 20).max(8);
            self.canvas
                .fill_rect(bx, y - 4, w + 20, h + 8, Rgba::new(8, 10, 16, 185));
            self.canvas.fill_rect(bx, y - 4, 3, h + 8, state.cfg.accent);
            self.text.draw_volatile(
                &mut self.canvas,
                &line,
                bx + 10,
                y,
                MenuFont::Arial,
                17,
                true,
                Rgba::new(225, 240, 255, 255),
                None,
            );
            y += h + 14;

            if let Some([px, py, pz]) = state.world.player_xyz {
                let wline = format!(
                    "XYZ  {px:.1}, {py:.1}, {pz:.1}  |  PEDS {}/{}  |  VEHS {}/{}",
                    state.world.peds_active,
                    state.world.peds_max,
                    state.world.vehs_active,
                    state.world.vehs_max,
                );
                let (ww, wh) = self.text.measure_volatile(&wline, MenuFont::Arial, 16, true);
                let wbx = (right - ww - 20).max(8);
                self.canvas
                    .fill_rect(wbx, y - 4, ww + 20, wh + 8, Rgba::new(8, 10, 16, 185));
                self.canvas
                    .fill_rect(wbx, y - 4, 3, wh + 8, Rgba::new(82, 245, 145, 255));
                self.text.draw_volatile(
                    &mut self.canvas,
                    &wline,
                    wbx + 10,
                    y,
                    MenuFont::Arial,
                    16,
                    true,
                    Rgba::new(210, 255, 224, 255),
                    None,
                );
                y += wh + 14;
            }
        }

        if state.cfg.display_xyzh {
            let text = if let Some([x, y, z]) = state.world.player_xyz {
                format!(
                    "X: {x:.1}   Y: {y:.1}   Z: {z:.1}   H: {:.0}° {}",
                    state.world.heading_deg.rem_euclid(360.0),
                    state.world.compass_cardinal()
                )
            } else {
                format!(
                    "X: {:.1}   Y: {:.1}   Z: {:.1}   H: {:.0}°",
                    state.custom_coords[0],
                    state.custom_coords[1],
                    state.custom_coords[2],
                    state.world.heading_deg.rem_euclid(360.0),
                )
            };
            let (w, h) = self.text.measure_volatile(&text, MenuFont::Arial, 17, true);
            let bx = (right - w - 20).max(8);
            self.canvas
                .fill_rect(bx, y - 4, w + 20, h + 8, Rgba::new(0, 0, 0, 175));
            self.text.draw_volatile(
                &mut self.canvas,
                &text,
                bx + 10,
                y,
                MenuFont::Arial,
                17,
                true,
                Rgba::new(255, 255, 255, 245),
                None,
            );
            y += h + 14;
        }

        if state.cfg.display_clock {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let (h24, m, s) = if let Some(hms) = state.world.clock_hms {
                hms
            } else if state.time_sync_system {
                (((secs / 3600) % 24) as i32, ((secs / 60) % 60) as i32, (secs % 60) as i32)
            } else {
                (state.time_hour, state.time_minute, (secs % 60) as i32)
            };
            let clock = if state.cfg.clock_24h {
                format!("{h24:02}:{m:02}:{s:02}")
            } else {
                let ampm = if h24 >= 12 { "PM" } else { "AM" };
                let h12 = match h24 % 12 {
                    0 => 12,
                    v => v,
                };
                format!("{h12:02}:{m:02} {ampm}")
            };
            let (w, h) = self.text.measure_volatile(&clock, MenuFont::Impact, 24, true);
            let bx = (right - w - 20).max(8);
            self.canvas
                .fill_rect(bx, y - 4, w + 20, h + 8, Rgba::new(8, 10, 16, 175));
            self.text.draw_volatile(
                &mut self.canvas,
                &clock,
                bx + 10,
                y,
                MenuFont::Impact,
                24,
                true,
                Rgba::new(255, 255, 255, 245),
                Some((Rgba::new(0, 0, 0, 200), 1)),
            );
            y += h + 16;
        }

        // Classic Menyoo Circular Analogue Watch Face
        if state.cfg.display_analogue_clock {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let (h24, m, s) = if let Some(hms) = state.world.clock_hms {
                hms
            } else if state.time_sync_system {
                (((secs / 3600) % 24) as i32, ((secs / 60) % 60) as i32, (secs % 60) as i32)
            } else {
                (state.time_hour, state.time_minute, (secs % 60) as i32)
            };
            let r = 46.0f32;
            let cx = right as f32 - r - 6.0;
            let cy = y as f32 + r + 4.0;
            self.canvas.fill_circle(cx, cy, r + 3.0, Rgba::new(0, 0, 0, 210));
            self.canvas.fill_circle(cx, cy, r, Rgba::new(12, 16, 24, 215));
            // Single-pass analytical AA accent ring (replaces 48 per-segment `draw_line` calls!).
            self.canvas.stroke_circle(cx, cy, r, 2.0, state.cfg.titlebox);
            // 12 hour tick marks
            for i in 0..12 {
                let ang = (i as f32 / 12.0) * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
                let inner = if i % 3 == 0 { r - 10.0 } else { r - 6.0 };
                let thick = if i % 3 == 0 { 2.4 } else { 1.4 };
                self.canvas.draw_line(
                    cx + ang.cos() * inner,
                    cy + ang.sin() * inner,
                    cx + ang.cos() * (r - 2.0),
                    cy + ang.sin() * (r - 2.0),
                    thick,
                    Rgba::new(235, 242, 252, 225),
                );
            }
            // Hour, Minute, Second hands
            let ha = (((h24 % 12) as f32 + m as f32 / 60.0) / 12.0) * std::f32::consts::TAU
                - std::f32::consts::FRAC_PI_2;
            let ma = ((m as f32 + s as f32 / 60.0) / 60.0) * std::f32::consts::TAU
                - std::f32::consts::FRAC_PI_2;
            let sa = (s as f32 / 60.0) * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
            self.canvas.draw_line(cx, cy, cx + ha.cos() * (r * 0.50), cy + ha.sin() * (r * 0.50), 3.4, Rgba::new(255, 255, 255, 255));
            self.canvas.draw_line(cx, cy, cx + ma.cos() * (r * 0.72), cy + ma.sin() * (r * 0.72), 2.4, Rgba::new(220, 245, 255, 255));
            self.canvas.draw_line(cx, cy, cx + sa.cos() * (r * 0.80), cy + sa.sin() * (r * 0.80), 1.4, state.cfg.accent);
            self.canvas.fill_circle(cx, cy, 3.6, state.cfg.accent);
        }
    }

    /// Classic Menyoo Bottom-Right Digital Speedometer (MPH / KPH + Cyan->Magenta Bar).
    fn draw_speedometer(&mut self, state: &MenyooState) {
        let speed = if state.cfg.speedo_kph {
            state.world.speed_kph()
        } else {
            state.world.speed_mph()
        };
        let unit = if state.cfg.speedo_kph { "KPH" } else { "MPH" };
        let max_scale = if state.cfg.speedo_kph { 260.0 } else { 160.0 };
        let ratio = (speed / max_scale).clamp(0.0, 1.0);

        let card_w = 216i32;
        let card_h = 84i32;
        let x = CANVAS_W as i32 - card_w - 36;
        // Sit neatly above instructional buttons bar when menu is open!
        let y = if state.is_open && state.cfg.show_instructional {
            CANVAS_H as i32 - card_h - 74
        } else {
            CANVAS_H as i32 - card_h - 32
        };

        self.canvas.fill_rect(x, y, card_w, card_h, Rgba::new(10, 12, 18, 208));
        self.canvas.fill_rect(x, y, 4, card_h, state.cfg.titlebox);

        let num = format!("{:03}", speed.round() as u32);
        self.text.draw_volatile(
            &mut self.canvas,
            &num,
            x + 16,
            y + 6,
            MenuFont::Pricedown,
            46,
            true,
            Rgba::new(255, 255, 255, 255),
            Some((Rgba::new(0, 0, 0, 220), 2)),
        );
        self.text.draw(
            &mut self.canvas,
            unit,
            x + 114,
            y + 24,
            MenuFont::Caps,
            20,
            true,
            state.cfg.titlebox,
            None,
        );
        let dir = state.world.compass_cardinal();
        let (dw, _) = self.text.measure(dir, MenuFont::Caps, 16, true);
        self.text.draw(
            &mut self.canvas,
            dir,
            x + card_w - dw - 14,
            y + 26,
            MenuFont::Caps,
            16,
            true,
            state.cfg.accent,
            None,
        );

        // Sleek horizontal speed gauge bar (single-pass gradient span — replaces 188 `fill_rect` calls!)
        let bar_x = x + 14;
        let bar_y = y + card_h - 18;
        let bar_w = card_w - 28;
        self.canvas.fill_rect(bar_x, bar_y, bar_w, 8, Rgba::new(255, 255, 255, 34));
        let fill_w = ((bar_w as f32) * ratio).round() as i32;
        if fill_w > 0 {
            self.canvas.fill_horizontal_gradient_rect(
                bar_x,
                bar_y,
                fill_w,
                8,
                bar_w,
                state.cfg.titlebox,
                state.cfg.accent,
                245,
            );
        }
    }

    /// Top-Center Compass Heading Strip (`N / NE / E / SE / S / SW / W / NW` + degrees).
    fn draw_compass(&mut self, state: &MenyooState) {
        let w = 340i32;
        let h = 34i32;
        let x = (CANVAS_W as i32 - w) / 2;
        let y = 20i32;
        self.canvas.fill_rect(x, y, w, h, Rgba::new(8, 10, 16, 185));
        self.canvas.fill_rect(x, y + h - 2, w, 2, state.cfg.titlebox);

        let deg = state.world.heading_deg.rem_euclid(360.0);
        let label = format!(
            "◀   {}   {:03}°   ▶",
            state.world.compass_cardinal(),
            deg.round() as u32 % 360
        );
        let (lw, lh) = self.text.measure_volatile(&label, MenuFont::Caps, 18, true);
        self.text.draw_volatile(
            &mut self.canvas,
            &label,
            x + (w - lw) / 2,
            y + (h - lh) / 2 - 1,
            MenuFont::Caps,
            18,
            true,
            Rgba::new(240, 248, 255, 250),
            None,
        );
    }

    /// Consumes and draws all queued Plugin SDK v2 2D overlay primitives (`Rect` & `Text`).
    /// Colors are unpacked from `0xRR_GG_BB_AA` into premultiplied BGRA on the 1920x1080 canvas.
    fn draw_plugin_overlay_cmds(&mut self) {
        let cmds = super::plugins::take_plugin_draw_cmds();
        for cmd in cmds {
            match cmd {
                super::plugins::PluginDrawCmd::Rect { x, y, w, h, rgba } => {
                    let col = Rgba::new(
                        ((rgba >> 24) & 0xFF) as u8,
                        ((rgba >> 16) & 0xFF) as u8,
                        ((rgba >> 8) & 0xFF) as u8,
                        (rgba & 0xFF) as u8,
                    );
                    self.canvas.fill_rect(x, y, w, h, col);
                }
                super::plugins::PluginDrawCmd::Text { x, y, text, rgba } => {
                    let col = Rgba::new(
                        ((rgba >> 24) & 0xFF) as u8,
                        ((rgba >> 16) & 0xFF) as u8,
                        ((rgba >> 8) & 0xFF) as u8,
                        (rgba & 0xFF) as u8,
                    );
                    self.text.draw(
                        &mut self.canvas,
                        &text,
                        x,
                        y,
                        MenuFont::Arial,
                        16,
                        true,
                        col,
                        Some((Rgba::new(0, 0, 0, 190), 1)),
                    );
                }
            }
        }
    }

    /// Draws crisp floating 3D-projected nametag pills for synced IPv6/UDP P2P Co-Op peers.
    fn draw_coop_nametags(&mut self, cfg: &super::config::MenyooConfig) {
        let tags = super::coop::project_peer_nametags(CANVAS_W as f32, CANVAS_H as f32);
        self.draw_coop_nametag_list(&tags, cfg);
    }

    fn draw_coop_nametag_list(
        &mut self,
        tags: &[super::coop::CoopNametag],
        cfg: &super::config::MenyooConfig,
    ) {
        if tags.is_empty() {
            return;
        }
        let accent = Rgba::new(cfg.accent.r, cfg.accent.g, cfg.accent.b, 225);
        for tag in tags {
            if !tag.screen_x.is_finite()
                || !tag.screen_y.is_finite()
                || tag.screen_x < -40.0
                || tag.screen_x > CANVAS_W as f32 + 40.0
                || tag.screen_y < -40.0
                || tag.screen_y > CANVAS_H as f32 + 40.0
            {
                continue;
            }
            let dist_m = if tag.distance_m.is_finite() {
                tag.distance_m.clamp(0.0, 99_999.0)
            } else {
                0.0
            };
            let clean_lbl: String = {
                let t = tag.label.trim();
                if t.is_empty() {
                    "Peer".to_owned()
                } else {
                    t.chars().take(24).collect()
                }
            };
            let caption = if tag.dead {
                format!("{clean_lbl}  MUERTO")
            } else if tag.in_vehicle {
                format!("{clean_lbl} [CAR]  {dist_m:.0}m")
            } else {
                format!("{clean_lbl}  {dist_m:.0}m")
            };
            let (tw, th) = self.text.measure_volatile(&caption, MenuFont::Arial, 14, true);
            let pill_w = (tw + 26).clamp(64, 340);
            let pill_h = (th + 10).max(24);
            let cx = tag.screen_x.round() as i32;
            let cy = tag.screen_y.round() as i32;
            let px = (cx - pill_w / 2).clamp(8, CANVAS_W as i32 - pill_w - 8);
            // Leave 14px bottom margin so the downward chevron at `py + pill_h + 4` never clips.
            let py = (cy - pill_h - 6).clamp(8, CANVAS_H as i32 - pill_h - 14);
            let r = (pill_h as f32) * 0.5;

            self.canvas
                .fill_rounded_rect(px, py, pill_w, pill_h, r, Rgba::new(10, 14, 24, 212));
            self.canvas
                .stroke_rounded_rect(px, py, pill_w, pill_h, r, r, r, r, 1.25, accent);
            let dot_col = if tag.dead {
                Rgba::new(235, 64, 52, 255)
            } else if tag.in_vehicle {
                Rgba::new(56, 210, 255, 255)
            } else {
                Rgba::new(46, 232, 145, 255)
            };
            // Their health: a thin bar along the bottom of the pill (green / yellow / red).
            if !tag.dead
                && let Some(h) = tag.health.filter(|h| h.is_finite())
            {
                let h = h.clamp(0.0, 1.0);
                let bw = pill_w - 20;
                let by = py + pill_h - 5;
                self.canvas.fill_rect(px + 10, by, bw, 3, Rgba::new(40, 44, 52, 230));
                let col = if h > 0.5 {
                    Rgba::new(46, 232, 145, 255)
                } else if h > 0.25 {
                    Rgba::new(250, 200, 40, 255)
                } else {
                    Rgba::new(235, 64, 52, 255)
                };
                let fw = ((bw as f32) * h).round() as i32;
                if fw > 0 {
                    self.canvas.fill_rect(px + 10, by, fw, 3, col);
                }
            }
            self.canvas.fill_circle(
                (px + 12) as f32,
                py as f32 + (pill_h as f32) * 0.5,
                3.6,
                dot_col,
            );
            let shown = fit_text_ellipsis(
                &mut self.text,
                &caption,
                MenuFont::Arial,
                14,
                true,
                pill_w - 24,
            );
            self.text.draw_volatile(
                &mut self.canvas,
                &shown,
                px + 20,
                py + (pill_h - th) / 2,
                MenuFont::Arial,
                14,
                true,
                Rgba::new(248, 252, 255, 255),
                Some((Rgba::new(0, 0, 0, 185), 1)),
            );
            let ptr_x = cx.clamp(px + 10, px + pill_w - 10) as f32;
            self.canvas
                .draw_chevron(ptr_x, (py + pill_h + 4) as f32, 4.2, 1, accent);
        }
    }

    /// Compact Object Spooner HUD card at top-center/below-compass when Spooner Mode is ON.
    fn draw_spooner_hud(&mut self, state: &MenyooState) {
        let hud = super::hook::spooner_hud_snapshot();
        let w = 520i32;
        let h = 64i32;
        let x = (CANVAS_W as i32 - w) / 2;
        let y = if state.cfg.display_compass { 62 } else { 20 };

        self.canvas.fill_rect(x, y, w, h, Rgba::new(10, 12, 20, 212));
        self.canvas.fill_rect(x, y, w, 3, state.cfg.titlebox);
        self.canvas.fill_rect(x, y + h - 2, w, 2, state.cfg.accent);

        let status = if hud.pending_spawn {
            "OBJECT SPOONER  •  STREAMING PROP MODEL...".to_owned()
        } else if hud.total_count == 0 {
            "OBJECT SPOONER  •  NO PROP SELECTED  (SPAWN OR GRAB IN MENU)".to_owned()
        } else {
            let flags = match (hud.frozen, hud.invincible, hud.attached) {
                (_, _, true) => "ATTACHED",
                (true, true, false) => "FROZEN | GOD",
                (true, false, false) => "FROZEN",
                (false, true, false) => "GOD",
                (false, false, false) => "DYNAMIC",
            };
            format!(
                "SPOONER #{}/{}  [0x{:08X}]  XYZ {:.1}, {:.1}, {:.1}  ({})",
                hud.selected_idx + 1,
                hud.total_count,
                (hud.selected_hash64 >> 32) as u32,
                hud.selected_pos[0],
                hud.selected_pos[1],
                hud.selected_pos[2],
                flags
            )
        };
        let status_fit = fit_text_ellipsis(&mut self.text, &status, MenuFont::Caps, 14, true, w - 24);
        let (sw, _) = self.text.measure_volatile(&status_fit, MenuFont::Caps, 14, true);
        self.text.draw_volatile(
            &mut self.canvas,
            &status_fit,
            x + (w - sw) / 2,
            y + 11,
            MenuFont::Caps,
            14,
            true,
            Rgba::new(245, 250, 255, 255),
            None,
        );
        let keys = fit_text_ellipsis(
            &mut self.text,
            "KEYS (MENU CLOSED):  I/J/K/L MOVE   |   U/O HEIGHT   |   N/M YAW   |   DEL DELETE",
            MenuFont::Caps,
            12,
            false,
            w - 24,
        );
        let (kw, _) = self.text.measure(&keys, MenuFont::Caps, 12, false);
        self.text.draw(
            &mut self.canvas,
            &keys,
            x + (w - kw) / 2,
            y + 38,
            MenuFont::Caps,
            12,
            false,
            state.cfg.accent,
            None,
        );
    }

    /// Centered GTA Keyboard Input / Search Modal (`TextPrompt`).
    fn draw_text_prompt(
        &mut self,
        prompt: &super::menu::TextPrompt,
        cfg: &super::config::MenyooConfig,
        stuff_dir: &Path,
        phase: f32,
    ) {
        let mw = 560i32;
        let mh = 178i32;
        let mx = (CANVAS_W as i32 - mw) / 2;
        let my = (CANVAS_H as i32 - mh) / 2;

        if cfg.modern_ui {
            let pal = derive_modern_palette(cfg);
            let r = 14.0f32;
            let bar_h = 46i32;
            self.canvas.fill_rect(
                0,
                0,
                CANVAS_W as i32,
                CANVAS_H as i32,
                Rgba::new(2, 5, 12, 135),
            );
            self.canvas
                .draw_soft_shadow(mx, my, mw, mh, r, 0, 14, 24.0, 190);
            self.canvas
                .fill_rounded_rect(mx, my, mw, mh, r, pal.body_bg);
            self.canvas.fill_rounded_gradient(
                mx,
                my,
                mw,
                bar_h,
                r,
                r,
                0.0,
                0.0,
                pal.head_top,
                pal.head_bot,
                true,
            );
            self.canvas.fill_rect(
                mx + 2,
                my + bar_h - 1,
                mw - 4,
                1,
                Rgba::new(255, 255, 255, 52),
            );

            let is_search = matches!(
                prompt.kind,
                TextPromptKind::VehicleSearch
                    | TextPromptKind::WeaponSearch
                    | TextPromptKind::PropSearch
                    | TextPromptKind::PedSearch
                    | TextPromptKind::OutfitSearch
                    | TextPromptKind::SkinSearch
                    | TextPromptKind::LiveStatSearch
                    | TextPromptKind::MissionSearch
                    | TextPromptKind::TattooSearch
                    | TextPromptKind::InventorySearch
            );
            let title_x = if is_search {
                let mask = *self.icons.resolve(stuff_dir, MenuIcon::Search);
                self.canvas
                    .blit_alpha_mask(mx + 26, my + bar_h / 2, ICON_SZ, &mask, pal.foot_text);
                mx + 44
            } else {
                mx + 18
            };
            let title_tr = crate::i18n::tr(&prompt.title);
            let (_, th) = self.text.measure(&title_tr, MenuFont::Arial, 17, true);
            self.text.draw(
                &mut self.canvas,
                &title_tr,
                title_x,
                my + (bar_h - th) / 2,
                MenuFont::Arial,
                17,
                true,
                pal.foot_text,
                None,
            );

            // Recessed rounded input well with theme accent focus ring
            let ix = mx + 18;
            let iy = my + 60;
            let iw = mw - 36;
            let ih = 44;
            self.canvas
                .fill_rounded_rect(ix, iy, iw, ih, 8.0, Rgba::new(4, 7, 14, 248));
            self.canvas.stroke_rounded_rect(
                ix, iy, iw, ih, 8.0, 8.0, 8.0, 8.0, 1.5, pal.border,
            );

            let blink = ((phase * 2.5) as u32) % 2 == 0;
            let shown = if blink {
                format!("{}|", prompt.buffer)
            } else {
                prompt.buffer.clone()
            };
            let (_, vh) = self.text.measure(&shown, MenuFont::Arial, 21, true);
            self.text.draw(
                &mut self.canvas,
                &shown,
                ix + 14,
                iy + (ih - vh) / 2,
                MenuFont::Arial,
                21,
                true,
                Rgba::new(248, 250, 252, 255),
                None,
            );

            let hint_tr = crate::i18n::tr(&prompt.hint);
            self.text.draw(
                &mut self.canvas,
                &hint_tr,
                mx + 18,
                my + 114,
                MenuFont::Arial,
                15,
                false,
                Rgba::new(196, 208, 224, 235),
                None,
            );
            let foot_tr = crate::i18n::tr("ENTER = Confirm   •   BKSP = Delete   •   ESC = Cancel");
            self.text.draw(
                &mut self.canvas,
                &foot_tr,
                mx + 18,
                my + 144,
                MenuFont::Arial,
                13,
                true,
                pal.break_text,
                None,
            );

            self.canvas
                .stroke_rounded_rect(mx, my, mw, mh, r, r, r, r, 1.5, pal.border);
            return;
        }

        // Soft fullscreen scrim so modal pops clearly
        self.canvas.fill_rect(0, 0, CANVAS_W as i32, CANVAS_H as i32, Rgba::new(0, 0, 0, 110));
        self.canvas.fill_rect(mx - 4, my - 4, mw + 8, mh + 8, Rgba::new(0, 0, 0, 200));
        self.canvas.fill_rect(mx, my, mw, mh, Rgba::new(12, 14, 22, 246));
        self.canvas.fill_gradient_nav(mx, my, mw, 42, cfg.titlebox, cfg.gradients);
        self.canvas.fill_rect(mx, my, mw, 3, cfg.accent);

        let title_tr = crate::i18n::tr(&prompt.title);
        self.text.draw(
            &mut self.canvas,
            &title_tr,
            mx + 16,
            my + 10,
            MenuFont::Caps,
            20,
            true,
            cfg.titletext,
            Some((Rgba::new(0, 0, 0, 200), 1)),
        );

        // Input box
        let ix = mx + 16;
        let iy = my + 58;
        let iw = mw - 32;
        let ih = 44;
        self.canvas.fill_rect(ix, iy, iw, ih, Rgba::new(6, 8, 14, 255));
        self.canvas.fill_rect(ix, iy + ih - 2, iw, 2, cfg.accent);

        let blink = ((phase * 2.5) as u32) % 2 == 0;
        let shown = if blink {
            format!("{}|", prompt.buffer)
        } else {
            prompt.buffer.clone()
        };
        self.text.draw(
            &mut self.canvas,
            &shown,
            ix + 12,
            iy + 10,
            MenuFont::Arial,
            22,
            true,
            Rgba::new(255, 255, 255, 255),
            None,
        );

        let hint_tr = crate::i18n::tr(&prompt.hint);
        self.text.draw(
            &mut self.canvas,
            &hint_tr,
            mx + 16,
            my + 112,
            MenuFont::Arial,
            15,
            false,
            Rgba::new(185, 198, 215, 235),
            None,
        );
        let foot_tr = crate::i18n::tr("ENTER = Confirm    |    BKSP = Delete    |    ESC = Cancel");
        self.text.draw(
            &mut self.canvas,
            &foot_tr,
            mx + 16,
            my + 140,
            MenuFont::Caps,
            13,
            true,
            cfg.accent,
            None,
        );
    }

    fn draw_crosshair(&mut self, style: usize, accent: Rgba) {
        let cx = (CANVAS_W / 2) as f32;
        let cy = (CANVAS_H / 2) as f32;
        match style {
            1 => {
                // Classic dot
                self.canvas.fill_circle(cx, cy, 4.0, Rgba::new(0, 0, 0, 200));
                self.canvas.fill_circle(cx, cy, 2.5, Rgba::new(255, 255, 255, 255));
            }
            2 => {
                // Tactical cross
                let col = Rgba::new(110, 255, 130, 235);
                self.canvas.draw_line(cx - 14.0, cy, cx - 4.0, cy, 2.0, col);
                self.canvas.draw_line(cx + 4.0, cy, cx + 14.0, cy, 2.0, col);
                self.canvas.draw_line(cx, cy - 14.0, cx, cy - 4.0, 2.0, col);
                self.canvas.draw_line(cx, cy + 4.0, cx, cy + 14.0, 2.0, col);
                self.canvas.fill_circle(cx, cy, 1.8, Rgba::new(255, 255, 255, 255));
            }
            _ => {
                // Neon Target Ring
                for i in 0..36 {
                    let a0 = (i as f32 / 36.0) * std::f32::consts::TAU;
                    let a1 = ((i + 1) as f32 / 36.0) * std::f32::consts::TAU;
                    self.canvas.draw_line(
                        cx + a0.cos() * 11.0,
                        cy + a0.sin() * 11.0,
                        cx + a1.cos() * 11.0,
                        cy + a1.sin() * 11.0,
                        2.0,
                        accent,
                    );
                }
                self.canvas.fill_circle(cx, cy, 2.2, Rgba::new(0, 245, 255, 255));
            }
        }
    }

    /// Authentic GTA shop-banner artwork rendered ONLY on Menyoo's shop submenus
    /// (`shopui_title_gunclub`, `shopui_title_carmod`, `shopui_title_carmod2`, `Menu.cpp` lines 389-401).
    fn draw_category_banner_art(&mut self, x: i32, y: i32, w: i32, h: i32, kind: u8) {
        match kind {
            1 => {
                // `shopui_title_gunclub`: AMMU-NATION classic red/navy patriotic banner!
                self.canvas.fill_rect(x, y, w, h, Rgba::new(18, 28, 54, 250));
                self.canvas.fill_rect(x, y, w, 12, Rgba::new(186, 22, 32, 255));
                self.canvas.fill_rect(x, y + h - 12, w, 12, Rgba::new(186, 22, 32, 255));
                self.canvas.fill_rect(x, y + 12, w, 3, Rgba::new(245, 245, 245, 245));
                self.canvas.fill_rect(x, y + h - 15, w, 3, Rgba::new(245, 245, 245, 245));
                // Subtle diagonal star-bar sheen
                for s in 0..5 {
                    let sx = x + 16 + s * 22;
                    self.canvas.fill_circle(sx as f32, (y + 6) as f32, 2.6, Rgba::new(255, 245, 220, 220));
                    self.canvas.fill_circle((x + w - 16 - s * 22) as f32, (y + 6) as f32, 2.6, Rgba::new(255, 245, 220, 220));
                }
                let lbl = "AMMU-NATION";
                let (tw, th) = self.text.measure(lbl, MenuFont::Pricedown, 42, true);
                self.text.draw(
                    &mut self.canvas,
                    lbl,
                    x + (w - tw) / 2,
                    y + (h - th) / 2 - 2,
                    MenuFont::Pricedown,
                    42,
                    true,
                    Rgba::new(255, 255, 255, 255),
                    Some((Rgba::new(140, 12, 18, 255), 2)),
                );
                let sub = crate::i18n::tr("TACTICAL ARMORY & LOADOUTS");
                let (sw, _) = self.text.measure(&sub, MenuFont::Caps, 11, true);
                self.text.draw(
                    &mut self.canvas,
                    &sub,
                    x + (w - sw) / 2,
                    y + h - 27,
                    MenuFont::Caps,
                    11,
                    true,
                    Rgba::new(235, 220, 180, 235),
                    None,
                );
            }
            2 => {
                // `shopui_title_carmod`: Los Santos / Menyoo Customs metallic chrome garage emblem!
                self.canvas.fill_gradient_nav(x, y, w, h, Rgba::new(28, 30, 38, 252), true);
                for i in 0..3 {
                    let col = match i {
                        0 => Rgba::new(212, 32, 54, 220),
                        1 => Rgba::new(242, 198, 64, 220),
                        _ => Rgba::new(0, 218, 240, 210),
                    };
                    self.canvas.draw_line(
                        (x + 16 + i * 11) as f32,
                        (y + h) as f32,
                        (x + 48 + i * 11) as f32,
                        y as f32,
                        6.0,
                        col,
                    );
                }
                let lbl = "MENYOO CUSTOMS";
                let (tw, th) = self.text.measure(lbl, MenuFont::Pricedown, 40, true);
                self.text.draw(
                    &mut self.canvas,
                    lbl,
                    x + (w - tw) / 2 + 12,
                    y + (h - th) / 2 - 4,
                    MenuFont::Pricedown,
                    40,
                    true,
                    Rgba::new(245, 248, 255, 255),
                    Some((Rgba::new(0, 0, 0, 240), 2)),
                );
                let sub = "MENYOO MOTORSPORTS  •  CUSTOMS";
                let (sw, _) = self.text.measure(sub, MenuFont::Caps, 11, true);
                self.text.draw(
                    &mut self.canvas,
                    sub,
                    x + (w - sw) / 2 + 12,
                    y + h - 22,
                    MenuFont::Caps,
                    11,
                    true,
                    Rgba::new(210, 220, 235, 220),
                    None,
                );
            }
            _ => {
                // `shopui_title_carmod2`: Exotic Garage / Spawner dark steel banner!
                self.canvas.fill_gradient_nav(x, y, w, h, Rgba::new(16, 22, 34, 252), true);
                for gx in (x..x + w).step_by(24) {
                    self.canvas.fill_rect(gx, y, 1, h, Rgba::new(255, 255, 255, 16));
                }
                self.canvas.fill_rect(x, y + h - 4, w, 4, Rgba::new(0, 225, 245, 220));
                let lbl = "GTA GARAGE";
                let (tw, th) = self.text.measure(lbl, MenuFont::Pricedown, 38, true);
                self.text.draw(
                    &mut self.canvas,
                    lbl,
                    x + (w - tw) / 2,
                    y + (h - th) / 2 - 4,
                    MenuFont::Pricedown,
                    38,
                    true,
                    Rgba::new(255, 255, 255, 255),
                    Some((Rgba::new(0, 0, 0, 240), 2)),
                );
                let sub = "DELIVERED FASTER THAN GTA PC";
                let (sw, _) = self.text.measure(sub, MenuFont::Caps, 11, true);
                self.text.draw(
                    &mut self.canvas,
                    sub,
                    x + (w - sw) / 2,
                    y + h - 22,
                    MenuFont::Caps,
                    11,
                    true,
                    Rgba::new(135, 235, 255, 230),
                    None,
                );
            }
        }
    }
}

/// Maximum share of `menu_w` a right-hand Tag/Slider control may occupy (`42%`).
const RIGHT_CONTROL_MAX_FRAC_NUM: i32 = 42;
const RIGHT_CONTROL_MAX_FRAC_DEN: i32 = 100;

/// Computes the x-coordinate for a row label inside `[span_left, span_right]` so centered
/// labels never collide with left icons or right-side controls.
#[inline]
fn compute_row_text_x(span_left: i32, span_right: i32, text_w: i32, centered: bool) -> i32 {
    if centered {
        span_left + ((span_right - span_left) - text_w).max(0) / 2
    } else {
        span_left
    }
}

struct ModernFooterLayout {
    badge_text: String,
    badge_x: i32,
    #[cfg(test)]
    badge_w: i32,
    badge_h: i32,
    count_text: String,
    count_x: i32,
    #[cfg(test)]
    count_w: i32,
    count_h: i32,
    scroll_arrows_cx: Option<f32>,
}

/// Computes collision-free Modern UI footer coordinates for `<KEY> TOGGLE • DX12`
/// (or `R1 + ◀ TOGGLE` / `RB + ◀ TOGGLE` on controller), optional up/down scroll arrows,
/// and the right-aligned `<cur> / <total>` counter.
#[allow(clippy::too_many_arguments)]
fn compute_modern_footer_layout(
    text_rast: &mut TextRasterizer,
    menu_x: i32,
    menu_w: i32,
    open_key_vk: u8,
    using_controller: bool,
    use_ps: bool,
    current_op: usize,
    total: usize,
) -> ModernFooterLayout {
    let count_text = format!("{} / {}", current_op + 1, total);
    let (count_w, count_h) = text_rast.measure(&count_text, MenuFont::Arial, 14, true);
    let count_x = menu_x + menu_w - count_w - 16;

    let has_scroll = total > MENU_MAXOP;
    let badge_x = menu_x + 16;
    // Scroll arrows span ~18px wide (`HALF_W = 8` + stroke) plus 10px margin on each side.
    let arrow_clearance = if has_scroll { 36 } else { 12 };
    let max_badge_w = (count_x - badge_x - arrow_clearance).max(48);

    let key_lbl = if using_controller {
        if use_ps {
            "R1 + ◀".to_owned()
        } else {
            "RB + ◀".to_owned()
        }
    } else {
        super::config::vk_name(open_key_vk).to_uppercase()
    };
    let toggle_word = crate::i18n::tr("TOGGLE");
    let full_badge = format!("{key_lbl} {toggle_word}  •  DX12");
    let badge_text = if text_rast.measure(&full_badge, MenuFont::Arial, 13, true).0 <= max_badge_w {
        full_badge
    } else {
        let compact = format!("{key_lbl} {toggle_word}");
        fit_text_ellipsis(text_rast, &compact, MenuFont::Arial, 13, true, max_badge_w)
    };
    let (badge_w, badge_h) = text_rast.measure(&badge_text, MenuFont::Arial, 13, true);

    let scroll_arrows_cx = if has_scroll {
        let min_cx = badge_x + badge_w + 16;
        let max_cx = count_x - 16;
        if min_cx <= max_cx {
            let ideal_cx = menu_x + menu_w / 2;
            Some(ideal_cx.clamp(min_cx, max_cx) as f32)
        } else {
            None
        }
    } else {
        None
    };

    ModernFooterLayout {
        badge_text,
        badge_x,
        #[cfg(test)]
        badge_w,
        badge_h,
        count_text,
        count_x,
        #[cfg(test)]
        count_w,
        count_h,
        scroll_arrows_cx,
    }
}

struct ToastHeaderLayout {
    sender_text: String,
    sender_x: i32,
    subtitle: Option<(String, i32)>,
}

/// Clamps toast `sender` and `subtitle` strictly inside the `card_w` horizontal bounds.
fn compute_toast_header_layout(
    text_rast: &mut TextRasterizer,
    base_x: i32,
    card_w: i32,
    text_pad_x: i32,
    sender: &str,
    subtitle: &str,
) -> ToastHeaderLayout {
    const RIGHT_PAD: i32 = 12;
    let sender_x = base_x + text_pad_x;
    let right_limit = base_x + card_w - RIGHT_PAD;
    let header_max_w = (right_limit - sender_x).max(0);
    let sender_text = fit_text_ellipsis(text_rast, sender, MenuFont::Arial, 16, true, header_max_w);
    let (sw, _) = text_rast.measure(&sender_text, MenuFont::Arial, 16, true);

    let subtitle_out = if subtitle.is_empty() {
        None
    } else {
        let sub_x = sender_x + 7 + sw;
        let sub_max_w = (right_limit - sub_x).max(0);
        if sub_max_w >= 18 {
            let fitted = fit_text_ellipsis(text_rast, subtitle, MenuFont::Arial, 14, false, sub_max_w);
            if fitted.is_empty() {
                None
            } else {
                Some((fitted, sub_x))
            }
        } else {
            None
        }
    };

    ToastHeaderLayout {
        sender_text,
        sender_x,
        subtitle: subtitle_out,
    }
}

/// Truncates `text` cleanly on UTF-8 char boundaries with `"..."` if wider than `max_w`
/// using O(log N) binary search over char count to minimize GDI measure calls.
fn fit_text_ellipsis(
    text_rast: &mut TextRasterizer,
    text: &str,
    style: MenuFont,
    px_h: i32,
    bold: bool,
    max_w: i32,
) -> String {
    if max_w <= 0 {
        return String::new();
    }
    if text_rast.measure(text, style, px_h, bold).0 <= max_w {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    let mut best = String::new();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let prefix: String = chars[..mid].iter().collect();
        let trimmed = prefix.trim_end();
        let candidate = if trimmed.is_empty() {
            "...".to_owned()
        } else {
            format!("{trimmed}...")
        };
        if text_rast.measure(&candidate, style, px_h, bold).0 <= max_w {
            best = candidate;
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    best
}

/// Greedy word wrap into at most `max_lines` lines; the last line ends in "..." if text is cut.
fn wrap_lines(
    text_rast: &mut TextRasterizer,
    text: &str,
    style: MenuFont,
    px_h: i32,
    bold: bool,
    max_w: i32,
    max_lines: usize,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cut = false;
    for word in text.split_whitespace() {
        let cand = if cur.is_empty() { word.to_owned() } else { format!("{cur} {word}") };
        if text_rast.measure(&cand, style, px_h, bold).0 <= max_w || cur.is_empty() {
            cur = cand;
        } else {
            lines.push(std::mem::take(&mut cur));
            if lines.len() >= max_lines {
                cut = true;
                break;
            }
            cur = word.to_owned();
        }
    }
    if !cut && !cur.is_empty() {
        lines.push(cur);
    }
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        cut = true;
    }
    if cut && let Some(last) = lines.last_mut() {
        let with_dots = format!("{last}...");
        *last = fit_text_ellipsis(text_rast, &with_dots, style, px_h, bold, max_w);
    }
    for l in lines.iter_mut() {
        if text_rast.measure(l, style, px_h, bold).0 > max_w {
            *l = fit_text_ellipsis(text_rast, l, style, px_h, bold, max_w);
        }
    }
    lines
}

/// Word-wraps `text` into at most 2 clean lines fitting within `max_w` pixels.
fn wrap_text(
    text_rast: &mut TextRasterizer,
    text: &str,
    style: MenuFont,
    px_h: i32,
    max_w: i32,
) -> Vec<String> {
    if text_rast.measure(text, style, px_h, false).0 <= max_w {
        return vec![text.to_owned()];
    }
    let mut lines = Vec::with_capacity(2);
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let candidate = if cur.is_empty() {
            word.to_owned()
        } else {
            format!("{cur} {word}")
        };
        if !cur.is_empty() && text_rast.measure(&candidate, style, px_h, false).0 > max_w {
            lines.push(cur);
            cur = word.to_owned();
            if lines.len() == 2 {
                break;
            }
        } else {
            cur = candidate;
        }
    }
    if lines.len() < 2 && !cur.is_empty() {
        lines.push(cur);
    }
    for line in &mut lines {
        if text_rast.measure(line, style, px_h, false).0 > max_w {
            *line = fit_text_ellipsis(text_rast, line, style, px_h, false, max_w);
        }
    }
    lines
}

/// Writes a 24-bit BMP snapshot of `canvas` over either a real loaded GTA
/// backdrop frame (with live CPU `PostFxParams` applied!) or the fallback twilight sky.
pub fn write_preview_bmp_over(
    canvas: &Canvas,
    backdrop: Option<&[u32]>,
    postfx: PostFxParams,
    path: &std::path::Path,
) -> std::io::Result<()> {
    let w = CANVAS_W as u32;
    let h = CANVAS_H as u32;
    let row_bytes = (w * 3) as usize;
    let mut bg = if let Some(b) = backdrop
        && b.len() == CANVAS_W * CANVAS_H
    {
        b.to_vec()
    } else {
        let mut grad = vec![0u32; CANVAS_W * CANVAS_H];
        for y in 0..CANVAS_H {
            let vf = y as f32 / CANVAS_H as f32;
            let bg_r = (26.0 + 95.0 * (1.0 - (vf - 0.55).abs() * 1.8).max(0.0)) as u32;
            let bg_g = (18.0 + 38.0 * (1.0 - vf)) as u32;
            let bg_b = (48.0 + 68.0 * (1.0 - vf * 0.7)) as u32;
            let px = 0xFF00_0000 | (bg_r << 16) | (bg_g << 8) | bg_b;
            grad[y * CANVAS_W..(y + 1) * CANVAS_W].fill(px);
        }
        grad
    };
    if postfx.is_active() {
        apply_cpu_postfx(&mut bg, CANVAS_W, CANVAS_H, postfx);
    }

    let mut out = Vec::with_capacity(54 + row_bytes * CANVAS_H);
    let file_size = (54 + row_bytes * CANVAS_H) as u32;
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&((row_bytes * CANVAS_H) as u32).to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    for y in (0..CANVAS_H).rev() {
        let row_off = y * CANVAS_W;
        for x in 0..CANVAS_W {
            let bg_px = bg[row_off + x];
            let bg_r = (bg_px >> 16) & 0xFF;
            let bg_g = (bg_px >> 8) & 0xFF;
            let bg_b = bg_px & 0xFF;
            let p = canvas.pixels[row_off + x];
            let sa = (p >> 24) & 0xFF;
            let sr = (p >> 16) & 0xFF;
            let sg = (p >> 8) & 0xFF;
            let sb = p & 0xFF;
            let inv = 255 - sa;
            let r = (sr + (bg_r * inv + 127) / 255).min(255) as u8;
            let g = (sg + (bg_g * inv + 127) / 255).min(255) as u8;
            let b = (sb + (bg_b * inv + 127) / 255).min(255) as u8;
            out.push(b);
            out.push(g);
            out.push(r);
        }
    }
    std::fs::write(path, out)
}

pub fn write_preview_bmp(canvas: &Canvas, path: &std::path::Path) -> std::io::Result<()> {
    write_preview_bmp_over(canvas, None, PostFxParams::default(), path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_chain_detects_installed_faces_and_falls_back() {
        let mut text = TextRasterizer::new();
        let present = create_gdi_font("Segoe UI", 20, FW_NORMAL.0 as i32, 0);
        let missing = create_gdi_font("Menyoo No Such Face 123", 20, FW_NORMAL.0 as i32, 0);
        assert!(text.face_matches(present, "Segoe UI"));
        assert!(!text.face_matches(missing, "Menyoo No Such Face 123"));
        // SAFETY: deleting fonts created above that were never cached.
        unsafe {
            let _ = DeleteObject(present.into());
            let _ = DeleteObject(missing.into());
        }
        // Every slot resolves to a usable font even with no GTA fonts installed.
        for style in [MenuFont::Arial, MenuFont::Italic, MenuFont::Caps, MenuFont::Impact, MenuFont::Pricedown] {
            assert!(!text.font(style, 20, false).is_invalid());
            assert!(text.measure("Menyoo", style, 20, false).0 > 0);
        }
    }

    #[test]
    fn modern_sdf_primitives_and_icons_render_cleanly() {
        let mut canvas = Canvas::new();
        canvas.fill_rounded_rect(100, 100, 200, 80, 14.0, Rgba::new(10, 20, 35, 240));
        // Center pixel is filled; outer corner pixel outside radius stays transparent.
        assert_ne!(canvas.pixels[140 * CANVAS_W + 200], 0);
        assert_eq!(canvas.pixels[100 * CANVAS_W + 100], 0);

        canvas.stroke_rounded_rect(
            100,
            100,
            200,
            80,
            14.0,
            14.0,
            14.0,
            14.0,
            1.5,
            Rgba::new(0, 217, 245, 220),
        );
        // Top-center border edge has visible cyan pixels.
        assert_ne!(canvas.pixels[100 * CANVAS_W + 200], 0);

        // Every built-in cleanroom SDF vector icon produces crisp non-empty coverage and stays inside margin.
        for icon in MenuIcon::ALL {
            let mask = render_sdf_icon(icon);
            let lit = mask.iter().filter(|&&a| a > 128).count();
            assert!(lit >= 18, "icon {:?} had too few lit pixels ({lit})", icon);
            assert!(lit <= 260, "icon {:?} overfilled box ({lit})", icon);
            // Outer corners of the 18x18 box remain clean transparent margin.
            assert_eq!(mask[0], 0, "icon {:?} clipped top-left corner", icon);
            assert_eq!(mask[ICON_SZ - 1], 0, "icon {:?} clipped top-right corner", icon);
        }
    }

    #[test]
    fn modern_palette_maintains_legible_contrast_across_all_16_themes() {
        for theme in super::super::config::THEMES {
            let mut cfg = super::super::config::MenyooConfig::default();
            cfg.apply_theme(theme);
            let pal = derive_modern_palette(&cfg);
            let foot_bg_luma = 0.5 * (color_luma(pal.foot_top) + color_luma(pal.foot_bot));
            let foot_fg_luma = color_luma(pal.foot_text);
            assert!(
                (foot_bg_luma - foot_fg_luma).abs() >= 70.0,
                "theme '{}' footer contrast too low: bg={foot_bg_luma:.1} fg={foot_fg_luma:.1}",
                theme.name
            );
            let sel_bg_luma = color_luma(pal.sel_bg);
            let sel_fg_luma = color_luma(pal.sel_text);
            assert!(
                (sel_bg_luma - sel_fg_luma).abs() >= 85.0,
                "theme '{}' selection pill contrast too low: bg={sel_bg_luma:.1} fg={sel_fg_luma:.1}",
                theme.name
            );
        }
    }

    #[test]
    fn modern_and_classic_render_without_panics() {
        let _guard = crate::TEST_INPUT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut renderer = MenyooRenderer::new();
        let mut state = MenyooState::new();
        state.is_open = true;
        state.cfg.modern_ui = true;
        renderer.render(&state);
        let modern_non_zero = renderer.canvas.pixels.iter().filter(|&&p| p != 0).count();
        assert!(modern_non_zero > 50_000, "modern menu rendered empty");

        state.cfg.modern_ui = false;
        renderer.render(&state);
        let classic_non_zero = renderer.canvas.pixels.iter().filter(|&&p| p != 0).count();
        assert!(classic_non_zero > 50_000, "classic menu rendered empty");
    }

    #[test]
    fn row_label_ellipsis_and_centered_bounds_prevent_overlap() {
        let mut text = TextRasterizer::new();
        let menu_x = 115i32;
        let menu_w = 384i32;
        let right_edge = menu_x + menu_w - 16;
        let max_right_w = (menu_w * RIGHT_CONTROL_MAX_FRAC_NUM) / RIGHT_CONTROL_MAX_FRAC_DEN;

        // BUG-15a & BUG-15b: long tag is capped to <= 42% of menu_w, leaving >= 140px for labels.
        let long_tag = "VERY LONG STATUS TAG VALUE THAT WOULD STARVE LABELS";
        let fitted_tag = fit_text_ellipsis(&mut text, long_tag, MenuFont::Arial, 14, true, max_right_w - 22);
        let (tag_w, _) = text.measure(&fitted_tag, MenuFont::Arial, 14, true);
        let right_reserved = tag_w + 22;
        assert!(
            right_reserved <= max_right_w,
            "right tag exceeded 42% cap: {right_reserved} > {max_right_w}"
        );
        assert!(fitted_tag.ends_with("..."), "expected ellipsis on truncated tag: {fitted_tag:?}");

        // Centered label with icon + capped right control stays strictly inside [span_left, span_right].
        let span_left = menu_x + 44;
        let span_right = right_edge - right_reserved - 6;
        assert!(span_right - span_left >= 140, "left label span starved: {}", span_right - span_left);

        let long_label = "Ultra Long Option Label Crossing Thirty Nine Characters Easily";
        let fitted_lbl = fit_text_ellipsis(&mut text, long_label, MenuFont::Arial, 17, false, span_right - span_left);
        let (lw, _) = text.measure(&fitted_lbl, MenuFont::Arial, 17, false);
        assert!(lw <= span_right - span_left, "label overflowed span: {lw} > {}", span_right - span_left);
        assert!(fitted_lbl.ends_with("..."), "expected ellipsis on long label: {fitted_lbl:?}");

        let centered_x = compute_row_text_x(span_left, span_right, lw, true);
        assert!(centered_x >= span_left, "centered label clipped left icon");
        assert!(centered_x + lw <= span_right, "centered label collided with right control");

        // Short centered label stays inside unobstructed span without colliding with right control.
        let (sw, _) = text.measure("Short", MenuFont::Arial, 17, false);
        let short_cx = compute_row_text_x(span_left, span_right, sw, true);
        assert!(short_cx >= span_left && short_cx + sw <= span_right);

        // Zero or tiny max_w never overflows.
        assert_eq!(fit_text_ellipsis(&mut text, "Hello", MenuFont::Arial, 16, false, 0), "");
    }

    #[test]
    fn modern_footer_scroll_arrows_never_collide_across_toggle_keys() {
        let mut text = TextRasterizer::new();
        let menu_x = 115i32;
        let menu_w = 384i32;
        // Test short, medium, and long VK names: F8 (0x77), INSERT (0x2D), NUMPAD 0 (0x60),
        // BACKSPACE (0x08), SCROLL LOCK (0x91), PAGE UP (0x21).
        for vk in [0x77u8, 0x2D, 0x60, 0x08, 0x91, 0x21] {
            for (using_ctrl, use_ps) in [(false, false), (true, false), (true, true)] {
                for total in [8usize, 42, 2714] {
                    let foot = compute_modern_footer_layout(
                        &mut text,
                        menu_x,
                        menu_w,
                        vk,
                        using_ctrl,
                        use_ps,
                        total - 1,
                        total,
                    );
                    if using_ctrl {
                        if use_ps {
                            assert!(foot.badge_text.starts_with("R1 +"));
                        } else {
                            assert!(foot.badge_text.starts_with("RB +"));
                        }
                    }
                    let badge_right = foot.badge_x + foot.badge_w;
                    assert!(
                        badge_right + 10 <= foot.count_x,
                        "vk=0x{vk:02X} total={total}: badge ({badge_right}) collided with counter ({})",
                        foot.count_x
                    );
                    assert!(
                        foot.count_x + foot.count_w <= menu_x + menu_w - 16 + 1,
                        "vk=0x{vk:02X}: counter overflowed panel right edge"
                    );
                    if total > MENU_MAXOP {
                        let fcx = foot.scroll_arrows_cx.expect("scroll arrows should appear when scrolling");
                        let arrow_left = fcx - 9.5;
                        let arrow_right = fcx + 9.5;
                        assert!(
                            arrow_left >= (badge_right as f32) + 4.0,
                            "vk=0x{vk:02X} total={total}: scroll arrow left ({arrow_left:.1}) collided with badge right ({badge_right})"
                        );
                        assert!(
                            arrow_right <= (foot.count_x as f32) - 4.0,
                            "vk=0x{vk:02X} total={total}: scroll arrow right ({arrow_right:.1}) collided with counter ({})",
                            foot.count_x
                        );
                    } else {
                        assert!(foot.scroll_arrows_cx.is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn playstation_dualsense_glyphs_and_inventory_icon_render_cleanly() {
        let mut canvas = Canvas::new();
        for (idx, glyph) in [
            PsGlyph::Cross,
            PsGlyph::Circle,
            PsGlyph::Square,
            PsGlyph::Triangle,
        ]
        .into_iter()
        .enumerate()
        {
            let cx = 60 + (idx as i32) * 40;
            let cy = 60;
            canvas.draw_ps_button(cx as f32, cy as f32, glyph);
            // Verify non-zero colored glyph pixels inside the 22x22 button cap!
            let mut colored = 0usize;
            for py in (cy - 10)..=(cy + 10) {
                for px in (cx - 10)..=(cx + 10) {
                    let argb = canvas.pixels[py as usize * CANVAS_W + px as usize];
                    let r = (argb >> 16) & 0xFF;
                    let g = (argb >> 8) & 0xFF;
                    let b = argb & 0xFF;
                    if r > 120 || g > 120 || b > 120 {
                        colored += 1;
                    }
                }
            }
            assert!(colored >= 16, "PS glyph {glyph:?} rendered too few bright pixels ({colored})");
        }
        // Verify MenuIcon::Inventory renders clean anti-aliased SDF coverage.
        let mask = render_sdf_icon(MenuIcon::Inventory);
        let lit = mask.iter().filter(|&&a| a > 32).count();
        assert!((24..=280).contains(&lit), "MenuIcon::Inventory lit pixels out of bounds: {lit}");
    }

    #[test]
    fn toast_header_clamps_long_subtitle_inside_card_width() {
        let mut text = TextRasterizer::new();
        let base_x = 34i32;
        let card_w = 348i32;
        let right_limit = base_x + card_w - 12;

        for pad in [11i32, 18] {
            let hdr = compute_toast_header_layout(
                &mut text,
                base_x,
                card_w,
                pad,
                "Menyoo Trainer",
                "Extremely Long Notification Subtitle That Would Overflow The 348px Toast Card Right Edge",
            );
            let (sw, _) = text.measure(&hdr.sender_text, MenuFont::Arial, 16, true);
            assert!(hdr.sender_x + sw <= right_limit);
            let (sub_text, sub_x) = hdr.subtitle.expect("subtitle should remain visible with ellipsis");
            assert!(sub_text.ends_with("..."), "expected ellipsis on overflowing toast subtitle: {sub_text:?}");
            let (sub_w, _) = text.measure(&sub_text, MenuFont::Arial, 14, false);
            assert!(
                sub_x + sub_w <= right_limit,
                "toast subtitle overflowed right limit: {} > {right_limit}",
                sub_x + sub_w
            );
        }
    }

    #[test]
    fn dirty_rect_tracking_selective_clear_and_gdi_text_cache_are_exact() {
        let _global_guard = crate::TEST_INPUT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _i18n_guard = crate::i18n::test_lock();
        let _ = crate::i18n::set_language("en");
        let mut renderer = MenyooRenderer::new();
        // Isolate canvas dirty-rect purity from concurrent `coop::tests` / `plugins::tests` threads.
        renderer.suppress_external_hud_overlays = true;
        let mut state = MenyooState::new();
        state.toasts.clear();
        state.is_open = false;
        state.cfg.display_fps = true;
        state.cfg.modern_ui = true;

        // 1. HUD-only frame: tight top-right dirty rect (< 5% of 1080p canvas).
        renderer.render(&state);
        let hud_rect = renderer.last_upload_rect().expect("hud rect");
        let hud_area = (hud_rect[2] - hud_rect[0]) * (hud_rect[3] - hud_rect[1]);
        assert!(
            hud_area < (CANVAS_W * CANVAS_H) / 10,
            "HUD-only dirty rect too large: {hud_rect:?} ({hud_area} px)"
        );
        // Every non-zero pixel on the canvas must lie strictly inside `hud_rect`.
        for y in 0..CANVAS_H {
            let row = y * CANVAS_W;
            for x in 0..CANVAS_W {
                if renderer.canvas.pixels[row + x] != 0 {
                    assert!(
                        x >= hud_rect[0] && x < hud_rect[2] && y >= hud_rect[1] && y < hud_rect[3],
                        "pixel ({x},{y}) escaped dirty rect {hud_rect:?}"
                    );
                }
            }
        }

        // 2. Open menu (cold render populates GDI text + soft-shadow caches).
        state.cfg.display_fps = false;
        state.cfg.show_instructional = false;
        state.is_open = true;
        renderer.render(&state);
        let first_misses = renderer.text.glyph_cache_misses;
        assert!(first_misses > 0, "expected initial GDI cache misses");

        // Second identical render hits GDI text cache + shadow cache with zero new GDI misses.
        let hits_before = renderer.text.glyph_cache_hits;
        let misses_before = renderer.text.glyph_cache_misses;
        renderer.render(&state);
        assert!(
            renderer.text.glyph_cache_hits > hits_before,
            "expected warm GDI text cache hits"
        );
        assert_eq!(
            renderer.text.glyph_cache_misses, misses_before,
            "expected zero new GDI misses on identical menu redraw"
        );
        let menu_rect = renderer.last_upload_rect().expect("menu rect");
        let menu_area = (menu_rect[2] - menu_rect[0]) * (menu_rect[3] - menu_rect[1]);
        assert!(
            menu_area < (CANVAS_W * CANVAS_H) / 3,
            "menu-only dirty rect should stay tight: {menu_rect:?}"
        );
        // Static cached shadow + GDI text redraw produces 100% bit-exact pixels.
        state.cfg.titlebox_globe = false;
        renderer.render(&state);
        let static1 = renderer.canvas.pixels.clone();
        renderer.render(&state);
        assert_eq!(renderer.canvas.pixels, static1, "cached shadow/text redraw drifted");

        // Measure warm open-menu Modern UI redraw latency (with Titlebox_Globe ON) + HUD-only latency.
        state.cfg.titlebox_globe = true;
        renderer.render(&state);
        let t0 = Instant::now();
        for _ in 0..20 {
            renderer.render(&state);
        }
        let open_ms = t0.elapsed().as_secs_f64() * 1000.0 / 20.0;
        let open_rect = renderer.last_upload_rect().expect("open rect");
        let open_kb = ((open_rect[2] - open_rect[0]) * (open_rect[3] - open_rect[1]) * 4) / 1024;

        state.is_open = false;
        state.cfg.display_fps = true;
        renderer.render(&state);
        renderer.render(&state);
        let t1 = Instant::now();
        for _ in 0..50 {
            renderer.render(&state);
        }
        let hud_ms = t1.elapsed().as_secs_f64() * 1000.0 / 50.0;
        let hud_r = renderer.last_upload_rect().expect("hud rect");
        let hud_kb = ((hud_r[2] - hud_r[0]) * (hud_r[3] - hud_r[1]) * 4) / 1024;
        println!(
            "RENDER_BENCH: warm_open_modern={open_ms:.3}ms ({open_kb} KB upload vs 8100 KB full) | warm_hud_only={hud_ms:.3}ms ({hud_kb} KB upload)"
        );

        // 3. Close menu: selective clear zeroes all pixels and returns the union rect so GPU clears cleanly!
        state.cfg.display_fps = false;
        state.is_open = false;
        renderer.render(&state);
        assert!(
            renderer.last_upload_rect().is_some(),
            "closing frame must report prev dirty rect for GPU clear upload"
        );
        assert!(
            renderer.canvas.pixels.iter().all(|&p| p == 0),
            "selective clear left ghost pixels after closing menu"
        );
        // Subsequent completely empty frame reports None (0 bytes to upload).
        renderer.render(&state);
        assert_eq!(renderer.last_upload_rect(), None);
    }

    #[test]
    fn wave10_submenu_icons_and_translated_modern_ui_render_cleanly() {
        let mk_sub = |label: &str, sub: SubmenuId| MenuItem {
            label: label.to_owned(),
            is_break: false,
            right: ItemRight::SubmenuArrow,
            description: String::new(),
            is_live: true,
            preview_colour: None,
            preview_spec: None,
            action: Action::OpenSub(sub),
        };
        assert_eq!(
            detect_menu_icon(
                &mk_sub("Stunt Maps & Builds", SubmenuId::SpoonerMaps),
                SubmenuId::ObjectSpooner
            ),
            Some(MenuIcon::Spooner)
        );
        assert_eq!(
            detect_menu_icon(
                &mk_sub("Scripts & Macros", SubmenuId::Scripts),
                SubmenuId::MainMenu
            ),
            Some(MenuIcon::Plugins)
        );
        assert_eq!(
            detect_menu_icon(
                &mk_sub("TRUE Rainbomizer", SubmenuId::Rainbomizer),
                SubmenuId::MainMenu
            ),
            Some(MenuIcon::Misc)
        );
        assert_eq!(
            detect_menu_icon(
                &mk_sub("Online (P2P Co-Op)", SubmenuId::CoopOnline),
                SubmenuId::MainMenu
            ),
            Some(MenuIcon::Players)
        );
        assert_eq!(
            detect_menu_icon(
                &mk_sub("VIP Nightlife & Party Hub", SubmenuId::VipNightlifeHub),
                SubmenuId::MainMenu
            ),
            Some(MenuIcon::Wardrobe)
        );

        // Verify starter language packs load and render accented UTF-8 cleanly in Modern + Classic UI.
        let _global_guard = crate::TEST_INPUT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _i18n_guard = crate::i18n::test_lock();
        let repo_cfg = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("config");
        if repo_cfg.join("languages").join("pt-BR.json").is_file() {
            crate::i18n::init_languages(&repo_cfg, "pt-BR");
            assert_eq!(crate::i18n::active_language(), "pt-BR");
            assert_eq!(crate::i18n::tr("Player Options").as_ref(), "Opções do Jogador");
            let mut renderer = MenyooRenderer::new();
            let mut state = MenyooState::new();
            state.is_open = true;
            state.cfg.modern_ui = true;
            renderer.render(&state);
            assert!(renderer.canvas.pixels.iter().any(|&p| p != 0));
            state.cfg.modern_ui = false;
            renderer.render(&state);
            assert!(renderer.canvas.pixels.iter().any(|&p| p != 0));
            assert!(crate::i18n::set_language("en"));
        }
    }

    #[test]
    fn v313_gdi_handle_leak_bound_and_caps_break_clipping_audit() {
        // 1. Track exact per-instance GDI handle creations vs deletions (HDC + HBITMAP + HFONT)
        //    across >120 distinct font sizes/styles (exceeding MAX_FONT_CACHE = 64) and after Drop.
        //    Fully deterministic and race-free under parallel `cargo test --workspace`!
        let live_counter;
        {
            let mut rast = TextRasterizer::new();
            live_counter = rast.gdi_live_handles.clone();
            let mut canvas = Canvas::new();
            for sz in 10..=90 {
                let _ = rast.measure("Sample Menu Label", MenuFont::Arial, sz, sz % 2 == 0);
                let _ = rast.draw(
                    &mut canvas,
                    "Sample",
                    10,
                    10,
                    MenuFont::Caps,
                    sz,
                    true,
                    Rgba::new(255, 255, 255, 255),
                    None,
                );
                assert!(
                    rast.fonts.len() <= MAX_FONT_CACHE,
                    "font cache exceeded cap: {}",
                    rast.fonts.len()
                );
                assert!(
                    live_counter.load(std::sync::atomic::Ordering::Relaxed)
                        <= (MAX_FONT_CACHE as isize) + 2,
                    "live GDI handles exceeded MAX_FONT_CACHE + HDC + HBITMAP"
                );
            }
            // MenuFont::Caps must measure identically to its uppercase draw text!
            let lower_w = rast.measure("appearance wardrobe", MenuFont::Caps, 12, true).0;
            let upper_w = rast.measure("APPEARANCE WARDROBE", MenuFont::Caps, 12, true).0;
            assert_eq!(lower_w, upper_w, "MenuFont::Caps measure must match uppercase draw width");

            // Binary-search fit_text_ellipsis must strictly respect max_w even on accented UTF-8!
            let long_pt = "Alternar Texturas do Traje (Corrigir Escuro) — Extra Long Overflow Test";
            let fitted = fit_text_ellipsis(&mut rast, long_pt, MenuFont::Arial, 17, false, 180);
            assert!(fitted.ends_with("..."), "expected ellipsis on clipped text: {fitted}");
            assert!(
                rast.measure(&fitted, MenuFont::Arial, 17, false).0 <= 180,
                "fitted text exceeded max_w=180"
            );
        }
        assert_eq!(
            live_counter.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "GDI handle leak detected after TextRasterizer::drop!"
        );
    }

    #[test]
    fn v314_render_measure_cache_volatile_hud_bounds_and_nametag_safety() {
        let _guard = crate::TEST_INPUT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut renderer = MenyooRenderer::new();
        let mut state = MenyooState::new();

        // 1. Measure cache hits on repeated measurements + draw() cross-populates measure_cache!
        let _ = renderer.text.draw(
            &mut renderer.canvas,
            "Cross Populate Check",
            10,
            10,
            MenuFont::Arial,
            16,
            true,
            Rgba::new(255, 255, 255, 255),
            None,
        );
        let mh0 = renderer.text.measure_cache_hits;
        let mm0 = renderer.text.measure_cache_misses;
        let _ = renderer.text.measure("Cross Populate Check", MenuFont::Arial, 16, true);
        assert_eq!(renderer.text.measure_cache_hits, mh0 + 1);
        assert_eq!(renderer.text.measure_cache_misses, mm0);

        // 2. Volatile 60 Hz HUD readouts must NOT pollute glyph_cache or measure_cache!
        let g_before = renderer.text.glyph_cache.len();
        let m_before = renderer.text.measure_cache.len();
        for i in 0..300 {
            let fps_str = format!("{}.{} FPS  ({}.{} ms)", 30 + (i % 90), i % 10, 11 + (i % 20), i % 10);
            let _ = renderer.text.measure_volatile(&fps_str, MenuFont::Impact, 26, true);
            let _ = renderer.text.draw_volatile(
                &mut renderer.canvas,
                &fps_str,
                1600,
                180,
                MenuFont::Impact,
                26,
                true,
                Rgba::new(112, 255, 145, 255),
                None,
            );
        }
        assert_eq!(renderer.text.glyph_cache.len(), g_before);
        assert_eq!(renderer.text.measure_cache.len(), m_before);

        // 3. Extreme menu_pos_x/y values clamp cleanly inside the 1920x1080 virtual canvas (Modern + Classic).
        state.is_open = true;
        state.cfg.menu_pos_x = 5.0;
        state.cfg.menu_pos_y = -5.0;
        state.cfg.display_speedo = true;
        state.cfg.display_compass = true;
        state.cfg.display_analogue_clock = true;
        for modern in [true, false] {
            state.cfg.modern_ui = modern;
            renderer.render(&state);
            let r = renderer.last_upload_rect().expect("clamped menu rect");
            assert!(r[0] < r[2] && r[2] <= CANVAS_W);
            assert!(r[1] < r[3] && r[3] <= CANVAS_H);
        }

        // 4. Co-Op 3D nametags clamp NaN distance, empty label, bottom chevron & far-offscreen peers safely!
        let tags = vec![
            super::super::coop::CoopNametag {
                label: "   ".to_owned(),
                distance_m: f32::NAN,
                screen_x: 960.0,
                screen_y: CANVAS_H as f32 + 20.0,
                in_vehicle: true,
                health: Some(0.3),
                dead: false,
            },
            super::super::coop::CoopNametag {
                label: "Offscreen Far Left Peer".to_owned(),
                distance_m: 42.0,
                screen_x: -180.0,
                screen_y: 500.0,
                in_vehicle: false,
                health: Some(f32::NAN),
                dead: true,
            },
        ];
        renderer.canvas.clear();
        renderer.canvas.dirty_rect = None;
        renderer.draw_coop_nametag_list(&tags, &state.cfg);
        let nr = renderer.canvas.dirty_rect.expect("visible clamped nametag rect");
        assert!(nr[3] <= CANVAS_H, "chevron overflowed bottom canvas edge: {nr:?}");
        assert!(nr[0] >= 800, "far-offscreen left peer (-180) should have been culled: {nr:?}");
    }

    #[test]
    fn v314_animated_header_search_button_renders_in_modern_and_classic() {
        let _guard = crate::TEST_INPUT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut renderer = MenyooRenderer::new();
        renderer.suppress_external_hud_overlays = true;
        let mut state = MenyooState::new();
        state.is_open = true;
        state.cfg.titlebox_globe = false;

        for modern in [true, false] {
            state.cfg.modern_ui = modern;
            let (bx, by, bw, bh) = state.header_search_button_rect();
            assert_eq!((bw, bh), (34, 34));

            // 1. Idle state renders frosted pill + SDF magnifying glass inside header rect.
            state.search_btn_hovered = false;
            state.search_btn_hover_t = 0.0;
            state.search_btn_click_at = None;
            state.search_btn_glint_at = None;
            renderer.render(&state);
            let idle_snap: Vec<u32> = ((by as usize)..((by + bh) as usize))
                .flat_map(|y| {
                    renderer.canvas.pixels[y * CANVAS_W + (bx as usize)..y * CANVAS_W + ((bx + bw) as usize)]
                        .iter()
                        .copied()
                })
                .collect();
            assert!(idle_snap.iter().any(|&p| p != 0), "idle search button pixels missing (modern={modern})");

            // 2. Hover + welcome glint + click ripple visibly animate pixels & stay inside canvas!
            state.search_btn_hovered = true;
            state.search_btn_hover_t = 1.0;
            state.search_btn_click_at = Some(Instant::now() - std::time::Duration::from_millis(120));
            state.search_btn_glint_at = Some(Instant::now() - std::time::Duration::from_millis(300));
            renderer.render(&state);
            let hover_snap: Vec<u32> = ((by as usize)..((by + bh) as usize))
                .flat_map(|y| {
                    renderer.canvas.pixels[y * CANVAS_W + (bx as usize)..y * CANVAS_W + ((bx + bw) as usize)]
                        .iter()
                        .copied()
                })
                .collect();
            assert_ne!(
                idle_snap, hover_snap,
                "hovered/clicked search button must visually animate (modern={modern})"
            );
            let r = renderer.last_upload_rect().expect("animated button rect");
            assert!(r[0] < r[2] && r[2] <= CANVAS_W && r[1] < r[3] && r[3] <= CANVAS_H);
        }
    }
}
