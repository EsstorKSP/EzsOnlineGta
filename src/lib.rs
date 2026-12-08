//! Menyoo DX12 — Universal DirectX 12 Overlay (integrated into DX12 Host).
//!
//! Opt-in behind `MENYOO_DX12=1` (default OFF so automated A/B benchmarks
//! remain 100% untouched). Provides:
//! - Pixel-faithful Menyoo DX12 UI (`Menu.cpp` geometry, gradients, rank-globe
//!   ON/OFF orbs, Pricedown outlined titlebox, animated `MP_MENU_GLARE`,
//!   `"REVAMPED FOR DirectX 12"` ribbon, 16 themes, colour swatch previews,
//!   bottom-left overlay feed toasts, and bottom-right instructional buttons).
//! - Authentic polyphonic frontend audio (`FocusIn`, `NAV_UP_DOWN`,
//!   `NAV_LEFT_RIGHT`, `SELECT`, `BACK`, `Text_Arrive_Tone`, `ERROR`) + drop-in
//!   custom `menyooStuff/Sounds/*.wav` support.
//! - Authentic keyboard (`F8`, Arrows/Numpad, Enter, Backspace) + Gamepad
//!   Controller (`RB + D-Pad Left`, D-Pad, A, B) controls with exact 630 ms
//!   `MenuPressTimer` hold-repeat and real `Menu::DisableControls()` suppression.
//! - Live DirectX 12 / DX12 Host engine hooks (`ambient.rs` real-time GI/SSAO/tint,
//!   Vision Hax filters, FPS cap, PerfMon toggle, shader+RT capture, live PC
//!   KB+M sensitivity/deadzone/invert, auto-sprint, auto-drive, rapid-fire,
//!   and controller rumble control).

pub mod config;
pub mod coop;
pub mod coop_items;
pub mod coop_world;
pub mod d3d12_quad;
pub mod gpu;
pub mod hook;
pub mod host_bridge;
pub mod i18n;
pub mod menu;
pub mod names;
pub mod plugins;
pub mod postfx;
pub mod previews;
pub mod render;
pub mod scripts;
pub mod sound;
pub mod trainer;

use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU8, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12GraphicsCommandList, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId, IsWindow,
};

use menu::{BRIDGE, MenyooState};
use postfx::PostFxParams;
use render::{CANVAS_H, CANVAS_W, MenyooRenderer};

pub use config::{block_all_game_input_while_open, set_block_all_game_input_while_open};

static PREVIEW_FORCED: AtomicBool = AtomicBool::new(false);
static PROXY_MODE: AtomicBool = AtomicBool::new(false);
static HOST_NOTES_PRESENT: AtomicBool = AtomicBool::new(false);
static HOST_FEEDS_GAMEPAD: AtomicBool = AtomicBool::new(false);
static PENDING_WHEEL: AtomicI32 = AtomicI32::new(0);
/// Lock-free `WM_KEYDOWN(open_vk)` edge forwarded from `proxy_wndproc` on the swapchain `HWND`,
/// ensuring `F7` toggles reliably even on `< 8 ms` taps or multi-window focus edge cases.
static PENDING_WNDPROC_OPEN: AtomicBool = AtomicBool::new(false);
static PENDING_WNDPROC_RELOAD: AtomicBool = AtomicBool::new(false);
static PENDING_FOCUS_RESET: AtomicBool = AtomicBool::new(false);
static WAS_FOCUSED: AtomicBool = AtomicBool::new(false);
static KEY_TIMER_NEEDS_SYNC: AtomicBool = AtomicBool::new(true);
static PAD_TIMER_NEEDS_SYNC: AtomicBool = AtomicBool::new(true);
static LAST_POLL_OPEN_MS: AtomicU64 = AtomicU64::new(0);
static LAST_WNDPROC_OPEN_MS: AtomicU64 = AtomicU64::new(0);
static PREV_RELOAD: AtomicBool = AtomicBool::new(false);
static PREV_OPEN_KEY: AtomicBool = AtomicBool::new(false);
static PREV_F6: AtomicBool = AtomicBool::new(false);
static PREV_FC_TOG: AtomicBool = AtomicBool::new(false);
static PREV_QUICK_BITS: AtomicU32 = AtomicU32::new(0);
static REBIND_WAIT_RELEASE: AtomicBool = AtomicBool::new(true);
static PREV_TEXT_PROMPT_OPEN: AtomicBool = AtomicBool::new(false);
static PREV_CTRL_F: AtomicBool = AtomicBool::new(false);
static PREV_LMB: AtomicBool = AtomicBool::new(false);
static PREV_RMB: AtomicBool = AtomicBool::new(false);
static PREV_KEYS: Mutex<[bool; 256]> = Mutex::new([false; 256]);
static BACKSPACE_REPEAT: Mutex<(Option<Instant>, Option<Instant>)> = Mutex::new((None, None));
static PAD_PREV_OPEN: AtomicBool = AtomicBool::new(false);
static PAD_TIMER: Mutex<PressTimer> = Mutex::new(PressTimer::new_const());
static START_INSTANT: OnceLock<Instant> = OnceLock::new();
/// Lock-free mirror of `MenyooState::text_prompt.is_some()` for zero-contention OS input hooks.
static TEXT_PROMPT_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Lock-free mirror of `MenyooState::pending_rebind.is_some()` for zero-contention OS input hooks.
static AWAITING_REBIND_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Lock-free CapsLock toggle mirror (`0 = unknown, 1 = off, 2 = on`), refreshed by `proxy_wndproc`
/// on the UI thread and toggled locally on `VK_CAPITAL` edges in standalone/preview mode.
static CAPS_LOCK_MIRROR: AtomicU8 = AtomicU8::new(0);
/// Synthetic/Unicode-keyboard (`scancode == 0`) characters forwarded from `WM_CHAR` while a
/// `TextPrompt` is active, drained on the input poller thread (never locks `RUNTIME` in `WndProc`).
static PENDING_SYNTH_CHARS: Mutex<Vec<char>> = Mutex::new(Vec::new());
/// Lock-free mirrors of config HUD/hotkey flags so closed-menu `Present()` & 125 Hz input polling
/// execute ZERO `RUNTIME` mutex locks and ZERO OS memory queries when idle.
static DISPLAY_FPS_ACTIVE: AtomicBool = AtomicBool::new(false);
static DISPLAY_TELEMETRY_ACTIVE: AtomicBool = AtomicBool::new(false);
static QUICK_HOTKEYS_ACTIVE: AtomicBool = AtomicBool::new(true);
/// Per-slot XInput connection tracking & backoff timestamps (disconnected ports re-probed at 1 Hz
/// instead of 500 HID calls/sec; connected ports stay at full 125 Hz).
static XINPUT_CONNECTED: [AtomicBool; 4] = [
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
];
static XINPUT_LAST_PROBE_MS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
/// Round-robin cursor & timestamp to stagger disconnected XInput probes (max 1 slot per 250 ms
/// instead of a 4-slot 4-6 ms driver stall burst every second for KB+M / PlayStation-only users!).
static XINPUT_NEXT_DISCONN_SLOT: AtomicUsize = AtomicUsize::new(0);
static XINPUT_LAST_DISCONN_TICK_MS: AtomicU64 = AtomicU64::new(0);
/// Fast relaxed flag avoiding `Once::call_once` synchronization overhead on every `Present()` frame.
static INPUT_THREAD_STARTED: AtomicBool = AtomicBool::new(false);
/// Exact DX12 swapchain HWND recorded by `dxgi.dll` so multi-monitor / mixed-DPI mouse mapping
/// targets the true render-target window rather than any transient IME/popup foreground HWND.
static SWAPCHAIN_HWND: AtomicUsize = AtomicUsize::new(0);
const XINPUT_DISCONNECTED_REPROBE_MS: u64 = 1000;
const XINPUT_DISCONNECTED_STAGGER_MS: u64 = 250;
/// Strict `>= 50%` analog stick & trigger thresholds for controller-activity arbitration across
/// XInput, WinMM, and RawHID so mild stick drift (`< 50%` / `<= 16384`) NEVER wakes navigation or
/// hijacks active controller focus / glyphs from another pad!
const PAD_ACTIVITY_STICK_I16: u16 = 16_384;
const PAD_ACTIVITY_STICK_WINMM: i32 = 16_384;
const PAD_ACTIVITY_STICK_NORM: f32 = 0.50;
const PAD_ACTIVITY_TRIGGER_U8: u8 = 48;
const JOY_IDLE_RESCAN_MS: u64 = 250;
const RAW_HID_STALE_MS: u64 = 500;
const HOST_XINPUT_STALE_MS: u64 = 400;
/// Active WinMM joystick/HID slot (`-1` = none), auto-detected controller family (`0=Xbox`, `1=PlayStation`, `2=Generic`),
/// and whether `JOYCAPSW.wCaps` advertises `JOYCAPS_HASPOV` (`0x0010`) so non-POV HID devices returning `dwPOV == 0`
/// can NEVER decode as a phantom permanent `D-Pad Up`!
static JOY_ACTIVE_SLOT: AtomicI32 = AtomicI32::new(-1);
static JOY_ACTIVE_KIND: AtomicU8 = AtomicU8::new(0);
static JOY_ACTIVE_HAS_POV: AtomicBool = AtomicBool::new(false);
static JOY_LAST_PROBE_MS: AtomicU64 = AtomicU64::new(0);
/// Lock-free snapshot of the latest Sony DualSense / DualShock 4 RawInput HID report snooped by `dxgi.dll`.
static RAW_HID_PAD_LAST_MS: AtomicU64 = AtomicU64::new(0);
static RAW_HID_PAD_MASK: AtomicU32 = AtomicU32::new(0);
static RAW_HID_PAD_TRIGS: AtomicU16 = AtomicU16::new(0);
static RAW_HID_PAD_LX_BITS: AtomicU32 = AtomicU32::new(0);
static RAW_HID_PAD_LY_BITS: AtomicU32 = AtomicU32::new(0);
static RAW_HID_PAD_KIND: AtomicU8 = AtomicU8::new(PAD_KIND_PLAYSTATION);
/// Lock-free snapshot of the latest host-side `XInputGetState` read snooped by `dxgi.dll`
/// (catches local `xinput1_3.dll` / `xinput9_1_0.dll` wrappers or ordinal `#100` `XInputGetStateEx`).
static HOST_XINPUT_LAST_MS: AtomicU64 = AtomicU64::new(0);
static HOST_XINPUT_BUTTONS: AtomicU16 = AtomicU16::new(0);
static HOST_XINPUT_TRIGS: AtomicU16 = AtomicU16::new(0);
static HOST_XINPUT_LX: AtomicI32 = AtomicI32::new(0);
static HOST_XINPUT_LY: AtomicI32 = AtomicI32::new(0);
/// Lock-free snapshot of the latest host-side `SDL_GetGamepadButton` / `SDL_PollEvent`
/// gamepad state snooped by `dxgi.dll` (gives 100% native PS5 DualSense / DS4 / Xbox support
/// on SDL3/SDL2 hosts with zero extra drivers!).
static HOST_SDL_LAST_MS: AtomicU64 = AtomicU64::new(0);
static HOST_SDL_BUTTONS: AtomicU32 = AtomicU32::new(0);
static HOST_SDL_RAW_MASK: AtomicU32 = AtomicU32::new(0);
/// Sticky last-active controller backend (`0=None, 1=XInput, 2=WinMM, 3=RawHID, 4=HostXInput, 5=HostSDL`)
/// so idle Xbox/virtual pads never steal focus or glyphs from an active PlayStation DualSense!
const PAD_SRC_NONE: u8 = 0;
const PAD_SRC_XINPUT: u8 = 1;
const PAD_SRC_WINMM: u8 = 2;
const PAD_SRC_RAW_HID: u8 = 3;
const PAD_SRC_HOST_XINPUT: u8 = 4;
const PAD_SRC_HOST_SDL: u8 = 5;
const HOST_SDL_STALE_MS: u64 = 500;
static LAST_ACTIVE_PAD_SRC: AtomicU8 = AtomicU8::new(PAD_SRC_NONE);
/// Previous open-menu canvas cursor coordinates used to gate hover updates on actual motion (`>= 2 px`).
static PREV_MOUSE_CX: AtomicI32 = AtomicI32::new(i32::MIN);
static PREV_MOUSE_CY: AtomicI32 = AtomicI32::new(i32::MIN);

/// Controller family values mirrored into `BRIDGE.pad_kind`.
pub const PAD_KIND_XBOX: u8 = 0;
pub const PAD_KIND_PLAYSTATION: u8 = 1;
pub const PAD_KIND_GENERIC: u8 = 2;
/// True while the `RB + D-Pad Left` controller toggle chord is held (until `D-Pad Left` releases).
static PAD_TOGGLE_CHORD_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Brief release latch armed when exiting `text_prompt` or `awaiting_rebind` (e.g. `Esc`/`Enter`)
/// so the closing keypress / trailing `WM_KEYUP` / `WM_CHAR` cannot leak into the host game.
static CAPTURE_CLOSE_VK: AtomicU32 = AtomicU32::new(0);
static CAPTURE_CLOSE_MIN_MS: AtomicU64 = AtomicU64::new(0);
static CAPTURE_CLOSE_MAX_MS: AtomicU64 = AtomicU64::new(0);
/// Controller capture-exit release latch mirroring `CAPTURE_CLOSE_*`: keeps captured buttons
/// (`D-Pad + A/B/X/Y/LB/RB/Start/Back`) suppressed across modal exit until released (50..500 ms).
static PAD_CAPTURE_PREV_ACTIVE: AtomicBool = AtomicBool::new(false);
static PAD_CAPTURE_CLOSE_ACTIVE: AtomicBool = AtomicBool::new(false);
static PAD_CAPTURE_CLOSE_MIN_MS: AtomicU64 = AtomicU64::new(0);
static PAD_CAPTURE_CLOSE_MAX_MS: AtomicU64 = AtomicU64::new(0);
static PAD_CAPTURE_NAV_HELD: AtomicU32 = AtomicU32::new(0);
static PAD_CAPTURE_XINPUT_HELD: [AtomicU16; 4] = [
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
];

/// XInput `wButtons` mask for D-Pad only (`UP | DOWN | LEFT | RIGHT`).
pub const XINPUT_MENU_DPAD_MASK: u16 = 0x000F;
/// XInput `wButtons` mask suppressed while Menyoo is open: D-Pad (`0x000F`) + `A` (`0x1000`) +
/// `B` (`0x2000`), leaving sticks, triggers, `X`, `Y`, `LB`, `RB`, `Start`, `Back`, `L3`, `R3`
/// completely usable for walking/driving in-game!
pub const XINPUT_MENU_NAV_MASK: u16 = 0x300F;
/// Close-release latch armed whenever Menyoo closes (`menu_open: true -> false`), keeping any
/// still-held `A` / `B` / `D-Pad` menu button suppressed until physically released (max 500 ms)
/// so closing the menu via `B` / `Circle` never triggers an in-game punch or phone action!
static MENU_NAV_PREV_OPEN: AtomicBool = AtomicBool::new(false);
static MENU_NAV_CLOSE_MAX_MS: AtomicU64 = AtomicU64::new(0);
static MENU_NAV_CLOSE_XINPUT_HELD: [AtomicU16; 4] = [
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
];
static MENU_NAV_CLOSE_SDL_HELD: AtomicU32 = AtomicU32::new(0);
/// XInput `wButtons` mask while `text_prompt` or `awaiting_rebind` (or its exit latch) is active:
/// D-Pad (`0x000F`) + Start/Back (`0x0030`) + LB/RB (`0x0300`) + A/B/X/Y (`0xF000`).
pub const XINPUT_CAPTURE_BUTTONS_MASK: u16 = 0xF33F;
/// Host/WinRT `BRIDGE.pad_buttons` mask matching [`XINPUT_CAPTURE_BUTTONS_MASK`]:
/// Menu/Start (`0x001`) + View/Back (`0x002`) + A/B/X/Y (`0x03C`) + D-Pad (`0x3C0`) + LB/RB (`0xC00`).
const PAD_CAPTURE_BUTTONS_MASK: u32 = 0x0FFF;

const CAPTURE_CLOSE_MIN_GRACE_MS: u64 = 50;
const CAPTURE_CLOSE_MAX_HOLD_MS: u64 = 500;

#[inline]
fn monotonic_ms() -> u64 {
    (START_INSTANT.get_or_init(Instant::now).elapsed().as_millis() as u64).saturating_add(1)
}

#[inline]
fn sync_capture_flags(state: &MenyooState) {
    let prompt_active = state.text_prompt.is_some();
    let rebind_active = state.pending_rebind.is_some();
    TEXT_PROMPT_ACTIVE.store(prompt_active, Ordering::Release);
    BRIDGE.text_prompt_active.store(prompt_active, Ordering::Release);
    AWAITING_REBIND_ACTIVE.store(rebind_active, Ordering::Release);
    BRIDGE.awaiting_rebind.store(rebind_active, Ordering::Release);
    DISPLAY_FPS_ACTIVE.store(state.cfg.display_fps, Ordering::Relaxed);
    DISPLAY_TELEMETRY_ACTIVE.store(state.cfg.display_telemetry, Ordering::Relaxed);
    QUICK_HOTKEYS_ACTIVE.store(state.cfg.quick_hotkeys, Ordering::Relaxed);
    if !state.is_open {
        KEY_TIMER_NEEDS_SYNC.store(true, Ordering::Relaxed);
        PAD_TIMER_NEEDS_SYNC.store(true, Ordering::Relaxed);
    }
    if prompt_active || rebind_active {
        PAD_CAPTURE_PREV_ACTIVE.store(true, Ordering::Release);
    } else if PAD_CAPTURE_PREV_ACTIVE.swap(false, Ordering::AcqRel) {
        arm_pad_capture_close_latch();
    }
}

fn arm_pad_capture_close_latch() {
    let now = monotonic_ms();
    PAD_CAPTURE_CLOSE_MIN_MS.store(
        now.saturating_add(CAPTURE_CLOSE_MIN_GRACE_MS),
        Ordering::Relaxed,
    );
    PAD_CAPTURE_CLOSE_MAX_MS.store(
        now.saturating_add(CAPTURE_CLOSE_MAX_HOLD_MS),
        Ordering::Relaxed,
    );
    PAD_CAPTURE_CLOSE_ACTIVE.store(true, Ordering::Release);
    PAD_CAPTURE_PREV_ACTIVE.store(false, Ordering::Release);
}

fn clear_pad_capture_close_latch() {
    PAD_CAPTURE_CLOSE_ACTIVE.store(false, Ordering::Release);
    PAD_CAPTURE_PREV_ACTIVE.store(false, Ordering::Release);
    PAD_CAPTURE_CLOSE_MIN_MS.store(0, Ordering::Relaxed);
    PAD_CAPTURE_CLOSE_MAX_MS.store(0, Ordering::Relaxed);
    PAD_CAPTURE_NAV_HELD.store(0, Ordering::Relaxed);
    for slot in &PAD_CAPTURE_XINPUT_HELD {
        slot.store(0, Ordering::Relaxed);
    }
}

#[inline]
fn pad_capture_any_held() -> bool {
    if PAD_CAPTURE_NAV_HELD.load(Ordering::Relaxed) != 0 {
        return true;
    }
    PAD_CAPTURE_XINPUT_HELD
        .iter()
        .any(|slot| slot.load(Ordering::Relaxed) != 0)
}

#[inline]
fn maybe_clear_pad_capture_close_latch() {
    if !pad_capture_any_held() {
        PAD_CAPTURE_CLOSE_ACTIVE.store(false, Ordering::Release);
        PAD_CAPTURE_CLOSE_MIN_MS.store(0, Ordering::Relaxed);
        PAD_CAPTURE_CLOSE_MAX_MS.store(0, Ordering::Relaxed);
    }
}

fn arm_capture_close_latch(closing_vk: u32) {
    let now = monotonic_ms();
    CAPTURE_CLOSE_MIN_MS.store(
        now.saturating_add(CAPTURE_CLOSE_MIN_GRACE_MS),
        Ordering::Relaxed,
    );
    CAPTURE_CLOSE_MAX_MS.store(
        now.saturating_add(CAPTURE_CLOSE_MAX_HOLD_MS),
        Ordering::Relaxed,
    );
    CAPTURE_CLOSE_VK.store(closing_vk, Ordering::Release);
    arm_pad_capture_close_latch();
}

fn clear_capture_close_latch() {
    CAPTURE_CLOSE_VK.store(0, Ordering::Release);
    CAPTURE_CLOSE_MIN_MS.store(0, Ordering::Relaxed);
    CAPTURE_CLOSE_MAX_MS.store(0, Ordering::Relaxed);
    clear_pad_capture_close_latch();
}

#[inline]
fn is_keyboard_vk(vk: u32) -> bool {
    (0x08..=0xFE).contains(&vk)
}

fn capture_close_latch_blocks_vk(vk: u32) -> bool {
    let latch_vk = CAPTURE_CLOSE_VK.load(Ordering::Acquire);
    if latch_vk == 0 {
        return false;
    }
    let now = monotonic_ms();
    let max_ms = CAPTURE_CLOSE_MAX_MS.load(Ordering::Relaxed);
    if now >= max_ms {
        clear_capture_close_latch();
        return false;
    }
    let min_ms = CAPTURE_CLOSE_MIN_MS.load(Ordering::Relaxed);
    if now < min_ms {
        return is_keyboard_vk(vk);
    }
    if key_down(latch_vk as i32) {
        return vk == latch_vk;
    }
    clear_capture_close_latch();
    false
}

fn capture_close_latch_blocks_char() -> bool {
    let latch_vk = CAPTURE_CLOSE_VK.load(Ordering::Acquire);
    if latch_vk == 0 {
        return false;
    }
    let now = monotonic_ms();
    let max_ms = CAPTURE_CLOSE_MAX_MS.load(Ordering::Relaxed);
    if now >= max_ms {
        clear_capture_close_latch();
        return false;
    }
    let min_ms = CAPTURE_CLOSE_MIN_MS.load(Ordering::Relaxed);
    if now < min_ms {
        return true;
    }
    if key_down(latch_vk as i32) {
        return true;
    }
    clear_capture_close_latch();
    false
}

pub(crate) fn push_mouse_wheel(delta: i32) {
    PENDING_WHEEL.fetch_add(delta, Ordering::Relaxed);
}

/// Forwards host `WM_MOUSEWHEEL` deltas from the host window proc into Menyoo.
pub fn notify_mouse_wheel(delta: i32) {
    push_mouse_wheel(delta);
}

/// Records the active DirectX 12 swapchain `HWND` (or `0` on `WM_NCDESTROY`) so mouse hit-testing
/// maps cursor coordinates cleanly on multi-monitor / mixed-DPI displays.
pub fn set_swapchain_hwnd(hwnd: usize) {
    SWAPCHAIN_HWND.store(hwnd, Ordering::Release);
}

/// Forwards a fresh (non-repeat) `WM_KEYDOWN` / `WM_SYSKEYDOWN` edge for Menyoo's configured open
/// key (`open_vk`) directly from the swapchain's subclassed `HWND`. Deduplicated cleanly against
/// the 125 Hz `GetAsyncKeyState` poller so a single press can never double-toggle.
pub fn notify_wndproc_open_key(ctrl_held: bool) {
    if !enabled() {
        return;
    }
    if ctrl_held {
        PENDING_WNDPROC_RELOAD.store(true, Ordering::Release);
    } else {
        PENDING_WNDPROC_OPEN.store(true, Ordering::Release);
    }
}

/// Clears all snooped SDL3/SDL2 gamepad button states (e.g. on `SDL_EVENT_GAMEPAD_REMOVED`
/// or window focus loss) so disconnecting a controller mid-press never leaves a button stuck.
pub fn clear_host_sdl_gamepad() {
    HOST_SDL_BUTTONS.store(0, Ordering::Relaxed);
    HOST_SDL_RAW_MASK.store(0, Ordering::Relaxed);
    HOST_SDL_LAST_MS.store(0, Ordering::Release);
    MENU_NAV_CLOSE_SDL_HELD.store(0, Ordering::Relaxed);
}

/// Lock-free notification called from `proxy_wndproc` on `WM_KILLFOCUS` / `WM_ACTIVATE(WA_INACTIVE)`
/// (`Alt+Tab`). Clears transient input latches immediately and schedules a full edge/repeat reset on
/// the next input poll without ever locking `RUNTIME` inside `WndProc`!
pub fn notify_focus_lost() {
    PENDING_FOCUS_RESET.store(true, Ordering::Release);
    PAD_TOGGLE_CHORD_ACTIVE.store(false, Ordering::Relaxed);
    PENDING_WHEEL.store(0, Ordering::Relaxed);
    PENDING_WNDPROC_OPEN.store(false, Ordering::Release);
    PENDING_WNDPROC_RELOAD.store(false, Ordering::Release);
    PREV_MOUSE_CX.store(i32::MIN, Ordering::Relaxed);
    PREV_MOUSE_CY.store(i32::MIN, Ordering::Relaxed);
    BRIDGE.freecam_roll_input.store(0, Ordering::Relaxed);
    RAW_HID_PAD_MASK.store(0, Ordering::Relaxed);
    HOST_XINPUT_BUTTONS.store(0, Ordering::Relaxed);
    clear_host_sdl_gamepad();
    clear_capture_close_latch();
    clear_menu_close_nav_latch();
    KEY_TIMER_NEEDS_SYNC.store(true, Ordering::Relaxed);
    PAD_TIMER_NEEDS_SYNC.store(true, Ordering::Relaxed);
}

fn reset_focus_input_state(clear_latches: bool) {
    PREV_RELOAD.store(false, Ordering::Relaxed);
    PREV_OPEN_KEY.store(false, Ordering::Relaxed);
    PREV_F6.store(false, Ordering::Relaxed);
    PREV_FC_TOG.store(false, Ordering::Relaxed);
    PREV_QUICK_BITS.store(0, Ordering::Relaxed);
    REBIND_WAIT_RELEASE.store(true, Ordering::Relaxed);
    PREV_TEXT_PROMPT_OPEN.store(false, Ordering::Relaxed);
    PREV_CTRL_F.store(false, Ordering::Relaxed);
    PREV_LMB.store(false, Ordering::Relaxed);
    PREV_RMB.store(false, Ordering::Relaxed);
    PAD_PREV_OPEN.store(false, Ordering::Relaxed);
    PAD_TOGGLE_CHORD_ACTIVE.store(false, Ordering::Relaxed);
    PENDING_WHEEL.store(0, Ordering::Relaxed);
    PREV_MOUSE_CX.store(i32::MIN, Ordering::Relaxed);
    PREV_MOUSE_CY.store(i32::MIN, Ordering::Relaxed);
    BRIDGE.freecam_roll_input.store(0, Ordering::Relaxed);
    KEY_TIMER_NEEDS_SYNC.store(true, Ordering::Relaxed);
    PAD_TIMER_NEEDS_SYNC.store(true, Ordering::Relaxed);
    if clear_latches {
        clear_capture_close_latch();
        clear_menu_close_nav_latch();
    }
    if let Ok(mut prev) = PREV_KEYS.lock() {
        prev.fill(false);
    }
    if let Ok(mut rep) = BACKSPACE_REPEAT.lock() {
        *rep = (None, None);
    }
    if let Ok(mut q) = PENDING_SYNTH_CHARS.lock() {
        q.clear();
    }
    if let Ok(mut pt) = PAD_TIMER.lock() {
        pt.reset_held();
    }
    if let Some(rt_lock) = RUNTIME.get()
        && let Ok(mut rt) = rt_lock.try_lock()
    {
        rt.timer.reset_held();
    }
}

/// Lock-free gate: returns `true` when Menyoo is currently open AND the user enabled
/// `Block ALL Game Input While Menu Open` (`block_all_game_input_while_open = true`).
#[inline]
pub fn blocks_game_all_analog_and_mouse() -> bool {
    enabled()
        && BRIDGE.menu_open.load(Ordering::Acquire)
        && config::block_all_game_input_while_open()
}

/// Enables Menyoo automatically when loaded as a drop-in DX12 proxy (`dxgi.dll`),
/// unless explicitly disabled via `MENYOO_DX12=0`.
pub fn enable_proxy_mode(stuff_dir: Option<std::path::PathBuf>) -> bool {
    if let Some(dir) = stuff_dir {
        config::set_default_stuff_dir(dir);
    }
    if let Ok(v) = std::env::var("MENYOO_DX12") {
        let t = v.trim();
        if t == "0" || t.eq_ignore_ascii_case("false") || t.eq_ignore_ascii_case("no") {
            return false;
        }
    }
    // Pre-resolve genuine unhooked Win32 input exports before any host IAT hooks are installed.
    let _ = resolve_real_get_async_key_state();
    let _ = resolve_xinput_get_state();
    PROXY_MODE.store(true, Ordering::Release);
    PREVIEW_FORCED.store(true, Ordering::Release);
    // Load `menyooConfig.ini` immediately so custom `open_key` / `startup_key` takes effect on frame 0.
    let _ = runtime();
    ensure_input_thread();
    true
}

/// Returns the active Win32 virtual-key code configured to toggle Menyoo (e.g. `0x76` = F7).
pub fn open_key_vk() -> u32 {
    BRIDGE.open_vk.load(Ordering::Relaxed)
}

/// Returns `true` when loaded via the standalone drop-in `dxgi.dll` proxy.
pub fn is_proxy_mode() -> bool {
    PROXY_MODE.load(Ordering::Relaxed)
}

/// Records the host process main-module base strictly for read-only Live Memory Scanning
/// on arbitrary DX12 titles without installing any game-specific hooks.
pub fn set_proxy_scan_base(base: usize) {
    if base != 0 && BRIDGE.title_image_base.load(Ordering::Relaxed) == 0 {
        BRIDGE.title_image_base.store(base as u64, Ordering::Relaxed);
    }
}

/// Scans the current process (main executable first, then mapped PE images via `VirtualQuery`)
/// to locate the image base matching `rvas.main_tick_callsite` -> `rvas.main_tick_orig_target`.
/// Returns `None` if `rvas` has no hook callsite configured or no matching PE is mapped yet.
pub fn auto_detect_title_image_base(rvas: &trainer::RvaTable) -> Option<usize> {
    if !rvas.loaded || rvas.main_tick_callsite == 0 || rvas.main_tick_orig_target == 0 {
        return None;
    }
    let matches_base = |base: usize| -> bool {
        if base < 0x10000 {
            return false;
        }
        let callsite = base.wrapping_add(rvas.main_tick_callsite as usize);
        let expected = base.wrapping_add(rvas.main_tick_orig_target as usize);
        if trainer::safe_read::<u8>(callsite) != Some(0xE8) {
            return false;
        }
        let Some(rel32) = trainer::safe_read::<i32>(callsite + 1) else {
            return false;
        };
        let actual = ((callsite + 5) as isize).wrapping_add(rel32 as isize) as usize;
        actual == expected
    };

    // 1. Fast path: native host/game main executable (`GetModuleHandleW(NULL)`).
    let main_mod = unsafe {
        windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()) as usize
    };
    if matches_base(main_mod) {
        return Some(main_mod);
    }

    // 2. Fast OS module-list scan (`K32EnumProcessModules`): finds `LoadLibraryExW`-mapped
    //    guest/title images in ~0.05 ms regardless of virtual-memory heap fragmentation!
    {
        use windows_sys::Win32::System::ProcessStatus::K32EnumProcessModules;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut mods: Vec<*mut std::ffi::c_void> = vec![std::ptr::null_mut(); 2048];
        let mut needed = 0u32;
        let ok = unsafe {
            K32EnumProcessModules(
                GetCurrentProcess(),
                mods.as_mut_ptr(),
                (mods.len() * std::mem::size_of::<*mut std::ffi::c_void>()) as u32,
                &mut needed,
            ) != 0
        };
        if ok {
            let count = (needed as usize / std::mem::size_of::<*mut std::ffi::c_void>()).min(mods.len());
            for &h in &mods[..count] {
                let b = h as usize;
                if b >= 0x10000 && b != main_mod && matches_base(b) {
                    return Some(b);
                }
            }
        }
    }

    // 2b. O(1) fast probe of standard 64-bit preferred title image base (`0x140000000`) before walking VADs.
    const PREFERRED_TITLE_BASE: usize = 0x1_4000_0000;
    if PREFERRED_TITLE_BASE != main_mod && matches_base(PREFERRED_TITLE_BASE) {
        return Some(PREFERRED_TITLE_BASE);
    }

    // 3. Fallback: scan committed 64 KB-aligned PE (`MZ` + `PE\0\0`) headers across virtual memory
    //    (covers custom non-LoadLibrary loaders & arena-mapped images where `region_base != alloc_base`).
    //    Uses kernel-guarded `ReadProcessMemory` directly (zero duplicate `VirtualQuery` syscalls!)
    //    and skips non-64KB-aligned sub-regions to eliminate Windows VAD-lock contention.
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let proc = unsafe { GetCurrentProcess() };
    let check_pe = |cand: usize| -> bool {
        if cand < 0x10000 || cand == main_mod || (cand & 0xFFFF) != 0 {
            return false;
        }
        let mut dos = [0u8; 64];
        let mut got = 0usize;
        let ok = unsafe {
            ReadProcessMemory(
                proc,
                cand as *const _,
                dos.as_mut_ptr().cast(),
                dos.len(),
                &mut got,
            ) != 0
        };
        if !ok || got < 64 || dos[0] != b'M' || dos[1] != b'Z' {
            return false;
        }
        let e_lfanew = u32::from_le_bytes([dos[0x3C], dos[0x3D], dos[0x3E], dos[0x3F]]);
        if !(0x40..0x4000).contains(&e_lfanew) {
            return false;
        }
        let mut sig = 0u32;
        let mut sig_got = 0usize;
        let sig_ok = unsafe {
            ReadProcessMemory(
                proc,
                cand.wrapping_add(e_lfanew as usize) as *const _,
                (&mut sig as *mut u32).cast(),
                4,
                &mut sig_got,
            ) != 0
        };
        sig_ok && sig_got == 4 && sig == 0x0000_4550 && matches_base(cand)
    };
    let mut cur: usize = 0x10000;
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    let max_addr: usize = 0x0000_7FFF_FFFF_0000;
    let mut probed = 0usize;
    let mut last_alloc = 0usize;
    while cur < max_addr && probed < 524_288 {
        probed += 1;
        let n = unsafe {
            VirtualQuery(
                cur as *const _,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if n == 0 || mbi.RegionSize == 0 {
            break;
        }
        let region_base = mbi.BaseAddress as usize;
        let alloc_base = mbi.AllocationBase as usize;
        let readable = mbi.State == MEM_COMMIT
            && (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)) == 0
            && mbi.Protect != 0;
        if readable {
            if (region_base & 0xFFFF) == 0 && check_pe(region_base) {
                return Some(region_base);
            }
            if alloc_base != region_base && alloc_base != last_alloc {
                last_alloc = alloc_base;
                if (alloc_base & 0xFFFF) == 0 && check_pe(alloc_base) {
                    return Some(alloc_base);
                }
            }
        }
        let next = region_base.saturating_add(mbi.RegionSize);
        if next <= cur {
            break;
        }
        cur = next;
    }
    None
}

/// Inspects large mapped PE images (`>= 64 MiB`) when [`auto_detect_title_image_base`] has not
/// yet matched `rvas.main_tick_callsite` and returns a concise diagnostic line explaining the
/// observed bytes at that RVA (strictly read-only, zero crashes).
pub fn diagnose_title_image_base_mismatch(rvas: &trainer::RvaTable) -> Option<String> {
    if !rvas.loaded || rvas.main_tick_callsite == 0 {
        return None;
    }
    let main_mod = unsafe {
        windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()) as usize
    };
    let mut candidates = Vec::<usize>::with_capacity(16);
    candidates.push(0x1_4000_0000usize);
    {
        use windows_sys::Win32::System::ProcessStatus::K32EnumProcessModules;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut mods: Vec<*mut std::ffi::c_void> = vec![std::ptr::null_mut(); 2048];
        let mut needed = 0u32;
        let ok = unsafe {
            K32EnumProcessModules(
                GetCurrentProcess(),
                mods.as_mut_ptr(),
                (mods.len() * std::mem::size_of::<*mut std::ffi::c_void>()) as u32,
                &mut needed,
            ) != 0
        };
        if ok {
            let count = (needed as usize / std::mem::size_of::<*mut std::ffi::c_void>()).min(mods.len());
            for &h in &mods[..count] {
                let b = h as usize;
                if b >= 0x10000 && b != main_mod && !candidates.contains(&b) {
                    candidates.push(b);
                }
            }
        }
    }
    for base in candidates {
        if base < 0x10000 || base == main_mod {
            continue;
        }
        if trainer::safe_read::<u16>(base) != Some(0x5A4D) {
            continue;
        }
        let Some(e_lfanew) = trainer::safe_read::<u32>(base + 0x3C) else {
            continue;
        };
        if !(0x40..0x4000).contains(&e_lfanew) {
            continue;
        }
        let nt = base.wrapping_add(e_lfanew as usize);
        if trainer::safe_read::<u32>(nt) != Some(0x0000_4550) {
            continue;
        }
        let size_of_image = trainer::safe_read::<u32>(nt + 0x50).unwrap_or(0) as usize;
        if size_of_image < 64 * 1024 * 1024 {
            continue;
        }
        let callsite = base.wrapping_add(rvas.main_tick_callsite as usize);
        let mut bytes = [0u8; 5];
        if trainer::safe_read_bytes(callsite, &mut bytes) {
            return Some(format!(
                "large PE base=0x{base:X} size={} MiB bytes@+0x{:X}=[{:02X} {:02X} {:02X} {:02X} {:02X}] (expected E8 rel32 -> +0x{:X})",
                size_of_image / (1024 * 1024),
                rvas.main_tick_callsite,
                bytes[0],
                bytes[1],
                bytes[2],
                bytes[3],
                bytes[4],
                rvas.main_tick_orig_target,
            ));
        }
        return Some(format!(
            "large PE base=0x{base:X} size={} MiB but +0x{:X} is unreadable",
            size_of_image / (1024 * 1024),
            rvas.main_tick_callsite,
        ));
    }
    None
}

/// Opt-in gate: `MENYOO_DX12=1` (default OFF).
pub fn enabled() -> bool {
    if PREVIEW_FORCED.load(Ordering::Relaxed) {
        return true;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("MENYOO_DX12")
            .ok()
            .is_some_and(|v| {
                let t = v.trim();
                t == "1" || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("yes")
            })
    })
}

pub(crate) fn force_enable_for_preview() {
    PREVIEW_FORCED.store(true, Ordering::Release);
    let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
    rt.state.open_menu();
}

/// Exact Menyoo `MenuPressTimer` (`Menu.cpp` lines 54-113):
/// 630 ms initial hold delay before rapid scroll repeats every 55 ms.
#[derive(Default)]
struct PressTimer {
    was_open: bool,
    prev_open: bool,
    prev_up: bool,
    prev_down: bool,
    prev_left: bool,
    prev_right: bool,
    prev_select: bool,
    prev_back: bool,
    held_dir: u8, // 0=none, 1=up, 2=down, 3=left, 4=right
    hold_started: Option<Instant>,
    last_repeat: Option<Instant>,
}

impl PressTimer {
    const INITIAL_DELAY: Duration = Duration::from_millis(630);
    const REPEAT_INTERVAL: Duration = Duration::from_millis(55);

    const fn new_const() -> Self {
        Self {
            was_open: false,
            prev_open: false,
            prev_up: false,
            prev_down: false,
            prev_left: false,
            prev_right: false,
            prev_select: false,
            prev_back: false,
            held_dir: 0,
            hold_started: None,
            last_repeat: None,
        }
    }

    fn reset_held(&mut self) {
        self.prev_open = false;
        self.prev_up = false;
        self.prev_down = false;
        self.prev_left = false;
        self.prev_right = false;
        self.prev_select = false;
        self.prev_back = false;
        self.held_dir = 0;
        self.hold_started = None;
        self.last_repeat = None;
    }

    #[allow(clippy::too_many_arguments)]
    fn step(
        &mut self,
        open: bool,
        up: bool,
        down: bool,
        left: bool,
        right: bool,
        select: bool,
        back: bool,
        via_controller: bool,
        needs_sync: &AtomicBool,
        state: &mut MenyooState,
    ) {
        let now = Instant::now();

        if open && !self.prev_open {
            state.toggle_open(via_controller);
        }
        self.prev_open = open;

        if !state.is_open {
            self.was_open = false;
            self.prev_up = up;
            self.prev_down = down;
            self.prev_left = left;
            self.prev_right = right;
            self.prev_select = select;
            self.prev_back = back;
            self.held_dir = 0;
            self.hold_started = None;
            self.last_repeat = None;
            needs_sync.store(true, Ordering::Relaxed);
            return;
        }

        // Open-transition anti-phantom-scroll guard: on ANY closed -> open transition (via F7,
        // WndProc fallback, RB + D-Pad Left, or programmatic open), latch `prev_*` to the live
        // inputs and clear `held_dir` so an already-held or drifting/stuck direction can NEVER
        // trigger infinite scrolling until it genuinely releases and presses fresh!
        let sync_requested = needs_sync.swap(false, Ordering::AcqRel);
        if !self.was_open || sync_requested {
            self.was_open = true;
            self.prev_up = up;
            self.prev_down = down;
            self.prev_left = left;
            self.prev_right = right;
            self.prev_select = select;
            self.prev_back = back;
            self.held_dir = 0;
            self.hold_started = None;
            self.last_repeat = None;
            return;
        }

        // Edge taps
        if up && !self.prev_up {
            state.nav_up(via_controller);
            self.held_dir = 1;
            self.hold_started = Some(now);
            self.last_repeat = Some(now);
        } else if down && !self.prev_down {
            state.nav_down(via_controller);
            self.held_dir = 2;
            self.hold_started = Some(now);
            self.last_repeat = Some(now);
        } else if left && !self.prev_left {
            state.nav_left_right(-1, via_controller);
            self.held_dir = 3;
            self.hold_started = Some(now);
            self.last_repeat = Some(now);
        } else if right && !self.prev_right {
            state.nav_left_right(1, via_controller);
            self.held_dir = 4;
            self.hold_started = Some(now);
            self.last_repeat = Some(now);
        }

        // Hold repeat after 630 ms
        let still_held = match self.held_dir {
            1 => up,
            2 => down,
            3 => left,
            4 => right,
            _ => false,
        };
        if !still_held {
            self.held_dir = 0;
            self.hold_started = None;
            self.last_repeat = None;
        } else if let (Some(started), Some(last)) = (self.hold_started, self.last_repeat)
            && now.duration_since(started) >= Self::INITIAL_DELAY
            && now.duration_since(last) >= Self::REPEAT_INTERVAL
        {
            self.last_repeat = Some(now);
            match self.held_dir {
                1 => state.nav_up(via_controller),
                2 => state.nav_down(via_controller),
                3 => state.nav_left_right(-1, via_controller),
                4 => state.nav_left_right(1, via_controller),
                _ => {}
            }
        }

        if select && !self.prev_select {
            state.nav_select(via_controller);
        }
        if back && !self.prev_back {
            state.nav_back(via_controller);
        }

        self.prev_up = up;
        self.prev_down = down;
        self.prev_left = left;
        self.prev_right = right;
        self.prev_select = select;
        self.prev_back = back;
    }
}

struct Runtime {
    state: MenyooState,
    renderer: MenyooRenderer,
    timer: PressTimer,
    last_render: Instant,
}

static RUNTIME: OnceLock<Mutex<Runtime>> = OnceLock::new();

fn runtime() -> &'static Mutex<Runtime> {
    RUNTIME.get_or_init(|| {
        let mut state = MenyooState::new();
        sync_capture_flags(&state);
        i18n::init_languages(&state.stuff_dir, &state.cfg.language);
        scripts::init_scripts(&state.stuff_dir);
        plugins::init_plugins(&state.stuff_dir, state.cfg.plugins_enabled);
        for (title, sub, body) in plugins::drain_notifications() {
            state.push_toast(&title, &sub, &body, Duration::from_secs(4), false);
        }
        Mutex::new(Runtime {
            state,
            renderer: MenyooRenderer::new(),
            timer: PressTimer::default(),
            last_render: Instant::now() - Duration::from_secs(1),
        })
    })
}

type GetAsyncKeyStateFn = unsafe extern "system" fn(i32) -> i16;

/// Resolves the genuine unhooked `user32!GetAsyncKeyState` directly via `GetProcAddress`
/// so Menyoo's own input polling never observes host `.exe` IAT suppression hooks.
fn resolve_real_get_async_key_state() -> Option<GetAsyncKeyStateFn> {
    static FN: OnceLock<Option<GetAsyncKeyStateFn>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        use windows_sys::Win32::System::LibraryLoader::{
            GetModuleHandleA, GetProcAddress, LoadLibraryA,
        };
        let mut h = GetModuleHandleA(b"user32.dll\0".as_ptr());
        if h.is_null() {
            h = LoadLibraryA(b"user32.dll\0".as_ptr());
        }
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"GetAsyncKeyState\0".as_ptr()).map(|p| {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, GetAsyncKeyStateFn>(p)
        })
    })
}

/// Real key state for other modules (larp hooks the normal `GetAsyncKeyState` and hides keys).
pub(crate) fn real_key_down(vk: i32) -> bool {
    key_down(vk)
}

#[inline]
fn key_down(vk: i32) -> bool {
    if let Some(f) = resolve_real_get_async_key_state() {
        // SAFETY: resolved genuine unhooked `user32!GetAsyncKeyState` entrypoint.
        return unsafe { f(vk) < 0 };
    }
    // SAFETY: fallback plain Win32 async key state query.
    unsafe { GetAsyncKeyState(vk) < 0 }
}

const MAX_TEXT_PROMPT_LEN: usize = 48;
const MAX_COOP_JOIN_ADDR_LEN: usize = 64;

#[inline]
fn text_prompt_max_len(kind: menu::TextPromptKind) -> usize {
    if kind == menu::TextPromptKind::CoopJoinAddr {
        MAX_COOP_JOIN_ADDR_LEN
    } else {
        MAX_TEXT_PROMPT_LEN
    }
}

/// Comprehensive virtual-key set scanned while a Menyoo `TextPrompt` modal is open.
/// Covers all US + ISO + ABNT2 + JIS printable letters, digits, numpad operators, and symbols.
const TEXT_PROMPT_PRINTABLE_VKS: &[usize] = &[
    // Space
    0x20,
    // Top-row digits `0`..=`9` (and Shift symbols `) ! @ # $ % ^ & * (`)
    0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39,
    // Letters `A`..=`Z`
    0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D,
    0x4E, 0x4F, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A,
    // Numpad `0`..=`9` and operators `* + - . /`
    0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6D, 0x6E, 0x6F,
    // OEM punctuation & international symbol keys (`;:` `=+` `,<` `-_` `.>` `/?` `` `~ `` ABNT2 `/?` `.`)
    0xBA, 0xBB, 0xBC, 0xBD, 0xBE, 0xBF, 0xC0, 0xC1, 0xC2,
    // OEM brackets, slash, quotes, OEM8, ISO OEM102 (`[{` `\|` `]}` `'"` OEM8 `<>`/`\|`)
    0xDB, 0xDC, 0xDD, 0xDE, 0xDF, 0xE2,
];

type GetKeyboardLayoutFn = unsafe extern "system" fn(u32) -> isize;
type MapVirtualKeyExWFn = unsafe extern "system" fn(u32, u32, isize) -> u32;
type ToUnicodeExFn =
    unsafe extern "system" fn(u32, u32, *const u8, *mut u16, i32, u32, isize) -> i32;
type GetKeyStateFn = unsafe extern "system" fn(i32) -> i16;

#[derive(Clone, Copy)]
struct TextInputWin32Fns {
    get_keyboard_layout: GetKeyboardLayoutFn,
    map_virtual_key_ex_w: MapVirtualKeyExWFn,
    to_unicode_ex: ToUnicodeExFn,
    get_key_state: Option<GetKeyStateFn>,
}

fn resolve_text_input_win32() -> Option<TextInputWin32Fns> {
    static FNS: OnceLock<Option<TextInputWin32Fns>> = OnceLock::new();
    *FNS.get_or_init(|| unsafe {
        use windows_sys::Win32::System::LibraryLoader::{
            GetModuleHandleA, GetProcAddress, LoadLibraryA,
        };
        let mut h = GetModuleHandleA(b"user32.dll\0".as_ptr());
        if h.is_null() {
            h = LoadLibraryA(b"user32.dll\0".as_ptr());
        }
        if h.is_null() {
            return None;
        }
        let gkl = GetProcAddress(h, b"GetKeyboardLayout\0".as_ptr())?;
        let mvk = GetProcAddress(h, b"MapVirtualKeyExW\0".as_ptr())?;
        let tue = GetProcAddress(h, b"ToUnicodeEx\0".as_ptr())?;
        let gks = GetProcAddress(h, b"GetKeyState\0".as_ptr()).map(|p| {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, GetKeyStateFn>(p)
        });
        Some(TextInputWin32Fns {
            get_keyboard_layout: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                GetKeyboardLayoutFn,
            >(gkl),
            map_virtual_key_ex_w: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                MapVirtualKeyExWFn,
            >(mvk),
            to_unicode_ex: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                ToUnicodeExFn,
            >(tue),
            get_key_state: gks,
        })
    })
}

type OpenClipboardFn = unsafe extern "system" fn(*mut std::ffi::c_void) -> i32;
type EmptyClipboardFn = unsafe extern "system" fn() -> i32;
type GetClipboardDataFn = unsafe extern "system" fn(u32) -> *mut std::ffi::c_void;
type SetClipboardDataFn =
    unsafe extern "system" fn(u32, *mut std::ffi::c_void) -> *mut std::ffi::c_void;
type CloseClipboardFn = unsafe extern "system" fn() -> i32;
type GlobalAllocFn = unsafe extern "system" fn(u32, usize) -> *mut std::ffi::c_void;
type GlobalFreeFn = unsafe extern "system" fn(*mut std::ffi::c_void) -> *mut std::ffi::c_void;
type GlobalLockFn = unsafe extern "system" fn(*mut std::ffi::c_void) -> *mut std::ffi::c_void;
type GlobalUnlockFn = unsafe extern "system" fn(*mut std::ffi::c_void) -> i32;
type GlobalSizeFn = unsafe extern "system" fn(*mut std::ffi::c_void) -> usize;

#[derive(Clone, Copy)]
struct ClipboardWin32Fns {
    open_clipboard: OpenClipboardFn,
    empty_clipboard: EmptyClipboardFn,
    get_clipboard_data: GetClipboardDataFn,
    set_clipboard_data: SetClipboardDataFn,
    close_clipboard: CloseClipboardFn,
    global_alloc: GlobalAllocFn,
    global_free: GlobalFreeFn,
    global_lock: GlobalLockFn,
    global_unlock: GlobalUnlockFn,
    global_size: GlobalSizeFn,
}

fn resolve_clipboard_win32() -> Option<ClipboardWin32Fns> {
    static FNS: OnceLock<Option<ClipboardWin32Fns>> = OnceLock::new();
    *FNS.get_or_init(|| unsafe {
        use windows_sys::Win32::System::LibraryLoader::{
            GetModuleHandleA, GetProcAddress, LoadLibraryA,
        };
        let mut u32_mod = GetModuleHandleA(b"user32.dll\0".as_ptr());
        if u32_mod.is_null() {
            u32_mod = LoadLibraryA(b"user32.dll\0".as_ptr());
        }
        let mut k32_mod = GetModuleHandleA(b"kernel32.dll\0".as_ptr());
        if k32_mod.is_null() {
            k32_mod = LoadLibraryA(b"kernel32.dll\0".as_ptr());
        }
        if u32_mod.is_null() || k32_mod.is_null() {
            return None;
        }
        let open = GetProcAddress(u32_mod, b"OpenClipboard\0".as_ptr())?;
        let empty = GetProcAddress(u32_mod, b"EmptyClipboard\0".as_ptr())?;
        let get_data = GetProcAddress(u32_mod, b"GetClipboardData\0".as_ptr())?;
        let set_data = GetProcAddress(u32_mod, b"SetClipboardData\0".as_ptr())?;
        let close = GetProcAddress(u32_mod, b"CloseClipboard\0".as_ptr())?;
        let galloc = GetProcAddress(k32_mod, b"GlobalAlloc\0".as_ptr())?;
        let gfree = GetProcAddress(k32_mod, b"GlobalFree\0".as_ptr())?;
        let glock = GetProcAddress(k32_mod, b"GlobalLock\0".as_ptr())?;
        let gunlock = GetProcAddress(k32_mod, b"GlobalUnlock\0".as_ptr())?;
        let gsize = GetProcAddress(k32_mod, b"GlobalSize\0".as_ptr())?;
        Some(ClipboardWin32Fns {
            open_clipboard: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                OpenClipboardFn,
            >(open),
            empty_clipboard: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                EmptyClipboardFn,
            >(empty),
            get_clipboard_data: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                GetClipboardDataFn,
            >(get_data),
            set_clipboard_data: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                SetClipboardDataFn,
            >(set_data),
            close_clipboard: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                CloseClipboardFn,
            >(close),
            global_alloc: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                GlobalAllocFn,
            >(galloc),
            global_free: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                GlobalFreeFn,
            >(gfree),
            global_lock: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                GlobalLockFn,
            >(glock),
            global_unlock: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                GlobalUnlockFn,
            >(gunlock),
            global_size: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                GlobalSizeFn,
            >(gsize),
        })
    })
}

/// Updates Menyoo's lock-free CapsLock state mirror from the foreground window's UI thread.
#[inline]
pub fn note_caps_lock_state(on: bool) {
    CAPS_LOCK_MIRROR.store(if on { 2 } else { 1 }, Ordering::Relaxed);
}

#[inline]
fn caps_lock_is_on() -> bool {
    match CAPS_LOCK_MIRROR.load(Ordering::Relaxed) {
        2 => true,
        1 => false,
        _ => {
            let on = resolve_text_input_win32()
                .and_then(|f| f.get_key_state)
                .is_some_and(|gks| unsafe { (gks(0x14) & 1) != 0 });
            CAPS_LOCK_MIRROR.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

/// Returns `true` for all printable ASCII characters (`0x20` space through `0x7E` `~`).
#[inline]
pub(crate) fn is_prompt_printable_char(c: char) -> bool {
    (0x20..=0x7E).contains(&(c as u32))
}

/// Queues a synthetic/Unicode-keyboard (`WM_CHAR` with `scancode == 0`) printable ASCII character
/// into Menyoo's active `TextPrompt` without locking `RUNTIME` on the window-proc thread.
pub fn push_synthetic_text_char(ch: char) {
    if !enabled() || !TEXT_PROMPT_ACTIVE.load(Ordering::Acquire) || !is_prompt_printable_char(ch) {
        return;
    }
    if let Ok(mut q) = PENDING_SYNTH_CHARS.try_lock()
        && q.len() < 64
    {
        q.push(ch);
    }
}

fn drain_synthetic_text_chars(out: &mut Vec<char>) {
    out.clear();
    if let Ok(mut q) = PENDING_SYNTH_CHARS.lock()
        && !q.is_empty()
    {
        std::mem::swap(out, &mut *q);
    }
}

/// Layout-independent Numpad digit and operator translation so Numpad typing works regardless of NumLock.
#[inline]
fn vk_to_numpad_ascii(vk: usize) -> Option<char> {
    match vk {
        0x60..=0x69 => Some((b'0' + (vk - 0x60) as u8) as char),
        0x6A => Some('*'),
        0x6B => Some('+'),
        0x6D => Some('-'),
        0x6E | 0xC2 => Some('.'),
        0x6F => Some('/'),
        _ => None,
    }
}

/// Complete US-QWERTY fallback mapping covering all 95 printable ASCII characters (`0x20..=0x7E`),
/// including shifted top-row symbols (`!@#$%^&*()`) and all OEM punctuation (`;:` `[{` `]}` `=+`
/// `,<` `-_` `.>` `/?` `` `~ `` `\|` `'"`).
pub(crate) fn vk_to_ascii_us_fallback(vk: usize, shift: bool, caps_lock: bool) -> Option<char> {
    if let Some(c) = vk_to_numpad_ascii(vk) {
        return Some(c);
    }
    match vk {
        0x20 => Some(' '),
        0x41..=0x5A => {
            let upper = shift ^ caps_lock;
            let b = vk as u8;
            Some(if upper { b as char } else { (b + 32) as char })
        }
        0x30 => Some(if shift { ')' } else { '0' }),
        0x31 => Some(if shift { '!' } else { '1' }),
        0x32 => Some(if shift { '@' } else { '2' }),
        0x33 => Some(if shift { '#' } else { '3' }),
        0x34 => Some(if shift { '$' } else { '4' }),
        0x35 => Some(if shift { '%' } else { '5' }),
        0x36 => Some(if shift { '^' } else { '6' }),
        0x37 => Some(if shift { '&' } else { '7' }),
        0x38 => Some(if shift { '*' } else { '8' }),
        0x39 => Some(if shift { '(' } else { '9' }),
        0xBA => Some(if shift { ':' } else { ';' }),
        0xBB => Some(if shift { '+' } else { '=' }),
        0xBC => Some(if shift { '<' } else { ',' }),
        0xBD => Some(if shift { '_' } else { '-' }),
        0xBE => Some(if shift { '>' } else { '.' }),
        0xBF | 0xC1 => Some(if shift { '?' } else { '/' }),
        0xC0 => Some(if shift { '~' } else { '`' }),
        0xDB => Some(if shift { '{' } else { '[' }),
        0xDC => Some(if shift { '|' } else { '\\' }),
        0xDD => Some(if shift { '}' } else { ']' }),
        0xDE => Some(if shift { '"' } else { '\'' }),
        0xE2 => Some(if shift { '>' } else { '<' }),
        _ => None,
    }
}

/// Translates a Win32 virtual key into a printable ASCII character using the foreground window's
/// active keyboard layout (`ToUnicodeEx` with `wFlags = 0x04` so dead-key state is never mutated),
/// supporting Shift, CapsLock, and international AltGr symbols (`[` `]` `@` `\` `|` `~` `{` `}`),
/// with an automatic fallback to [`vk_to_ascii_us_fallback`] on non-Latin layouts or dead keys.
fn translate_vk_with_hkl(
    vk: usize,
    shift: bool,
    alt_gr: bool,
    caps_lock: bool,
    hkl: isize,
) -> Option<char> {
    if let Some(c) = vk_to_numpad_ascii(vk) {
        return Some(c);
    }
    if hkl != 0
        && let Some(fns) = resolve_text_input_win32()
    {
        let mut ks = [0u8; 256];
        if shift {
            ks[0x10] = 0x80; // VK_SHIFT
            ks[0xA0] = 0x80; // VK_LSHIFT
        }
        if alt_gr {
            ks[0x11] = 0x80; // VK_CONTROL
            ks[0xA2] = 0x80; // VK_LCONTROL
            ks[0x12] = 0x80; // VK_MENU
            ks[0xA5] = 0x80; // VK_RMENU
        }
        if caps_lock {
            ks[0x14] = 0x01; // VK_CAPITAL toggle bit
        }
        // SAFETY: resolved genuine `user32!MapVirtualKeyExW` and `user32!ToUnicodeEx`;
        // `wFlags = 0x04` (`TOUNICODE_NO_STATE_CHANGE`) keeps kernel keyboard state untouched.
        let sc = unsafe { (fns.map_virtual_key_ex_w)(vk as u32, 0, hkl) };
        let mut wbuf = [0u16; 8];
        let ret = unsafe {
            (fns.to_unicode_ex)(
                vk as u32,
                sc,
                ks.as_ptr(),
                wbuf.as_mut_ptr(),
                wbuf.len() as i32,
                0x04,
                hkl,
            )
        };
        if ret > 0 {
            let count = (ret as usize).min(wbuf.len());
            for decoded in char::decode_utf16(wbuf[..count].iter().copied()) {
                if let Ok(c) = decoded
                    && is_prompt_printable_char(c)
                {
                    return Some(c);
                }
            }
        } else if ret == -1 {
            // Dead key (e.g. `~`, `^`, `` ` ``, `'`, `"` on US-Intl / EU / ABNT2): emit its
            // base printable ASCII symbol directly if present.
            if let Some(c) = char::from_u32(u32::from(wbuf[0]))
                && is_prompt_printable_char(c)
            {
                return Some(c);
            }
        }
    }
    if alt_gr {
        None
    } else {
        vk_to_ascii_us_fallback(vk, shift, caps_lock)
    }
}

/// Sanitizes clipboard text for a single-line Menyoo `TextPrompt`:
/// strips `\r`, `\n`, `\t`, control characters, and non-ASCII bytes; trims accidental leading or
/// trailing whitespace (e.g. copying `[2001:db8::1]:27015` from chat); preserves all printable
/// ASCII symbols (`0x20..=0x7E`); and clamps cleanly to `max_append` characters.
pub(crate) fn sanitize_clipboard_paste(raw: &str, max_append: usize) -> String {
    if max_append == 0 {
        return String::new();
    }
    let filtered: String = raw
        .chars()
        .filter(|&c| is_prompt_printable_char(c))
        .collect();
    let trimmed = filtered.trim();
    trimmed.chars().take(max_append).collect()
}

/// Safely reads UTF-16 (`CF_UNICODETEXT`, with `CF_TEXT` fallback) text from the Windows clipboard
/// using RAII guards for `GlobalUnlock` / `CloseClipboard` and a hard 2 KiB cap so pasting a
/// huge clipboard buffer never allocates or stalls the input poller.
fn read_clipboard_unicode_text() -> Option<String> {
    const CF_TEXT: u32 = 1;
    const CF_UNICODETEXT: u32 = 13;
    const MAX_CLIP_BYTES: usize = 2048;

    struct ClipboardGuard(CloseClipboardFn);
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                (self.0)();
            }
        }
    }
    struct GlobalLockGuard(GlobalUnlockFn, *mut std::ffi::c_void);
    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            unsafe {
                (self.0)(self.1);
            }
        }
    }

    let fns = resolve_clipboard_win32()?;
    let mut opened = unsafe { (fns.open_clipboard)(std::ptr::null_mut()) != 0 };
    if !opened {
        std::thread::sleep(Duration::from_millis(2));
        opened = unsafe { (fns.open_clipboard)(std::ptr::null_mut()) != 0 };
    }
    if !opened {
        return None;
    }
    let _clip_guard = ClipboardGuard(fns.close_clipboard);

    let h_uni = unsafe { (fns.get_clipboard_data)(CF_UNICODETEXT) };
    if !h_uni.is_null() {
        let byte_sz = unsafe { (fns.global_size)(h_uni) };
        let max_units = (byte_sz.min(MAX_CLIP_BYTES)) / 2;
        if max_units > 0 {
            let ptr = unsafe { (fns.global_lock)(h_uni) } as *const u16;
            if !ptr.is_null() {
                let _lock_guard = GlobalLockGuard(fns.global_unlock, h_uni);
                let slice = unsafe { std::slice::from_raw_parts(ptr, max_units) };
                let end = slice.iter().position(|&u| u == 0).unwrap_or(slice.len());
                return Some(String::from_utf16_lossy(&slice[..end]));
            }
        }
    }

    let h_ansi = unsafe { (fns.get_clipboard_data)(CF_TEXT) };
    if !h_ansi.is_null() {
        let byte_sz = unsafe { (fns.global_size)(h_ansi) };
        let max_bytes = byte_sz.min(MAX_CLIP_BYTES);
        if max_bytes > 0 {
            let ptr = unsafe { (fns.global_lock)(h_ansi) } as *const u8;
            if !ptr.is_null() {
                let _lock_guard = GlobalLockGuard(fns.global_unlock, h_ansi);
                let slice = unsafe { std::slice::from_raw_parts(ptr, max_bytes) };
                let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                return Some(String::from_utf8_lossy(&slice[..end]).into_owned());
            }
        }
    }
    None
}

/// Safely writes UTF-16 (`CF_UNICODETEXT`) text to the Windows clipboard using RAII guards
/// for `CloseClipboard` and guaranteed `GlobalFree` cleanup on any error path.
pub fn write_clipboard_unicode_text(text: &str) -> bool {
    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const MAX_WRITE_UNITS: usize = 4096;

    struct ClipboardGuard(CloseClipboardFn);
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                (self.0)();
            }
        }
    }

    let Some(fns) = resolve_clipboard_win32() else {
        return false;
    };
    let mut wide: Vec<u16> = text.encode_utf16().take(MAX_WRITE_UNITS - 1).collect();
    wide.push(0);
    let byte_len = wide.len().saturating_mul(std::mem::size_of::<u16>());

    let mut opened = unsafe { (fns.open_clipboard)(std::ptr::null_mut()) != 0 };
    if !opened {
        std::thread::sleep(Duration::from_millis(2));
        opened = unsafe { (fns.open_clipboard)(std::ptr::null_mut()) != 0 };
    }
    if !opened {
        return false;
    }
    let _clip_guard = ClipboardGuard(fns.close_clipboard);

    if unsafe { (fns.empty_clipboard)() } == 0 {
        return false;
    }
    let hmem = unsafe { (fns.global_alloc)(GMEM_MOVEABLE, byte_len) };
    if hmem.is_null() {
        return false;
    }
    let ptr = unsafe { (fns.global_lock)(hmem) } as *mut u16;
    if ptr.is_null() {
        unsafe {
            let _ = (fns.global_free)(hmem);
        }
        return false;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = (fns.global_unlock)(hmem);
    }
    // Once `SetClipboardData` succeeds, the OS owns `hmem` (do NOT call `GlobalFree`).
    let res = unsafe { (fns.set_clipboard_data)(CF_UNICODETEXT, hmem) };
    if res.is_null() {
        unsafe {
            let _ = (fns.global_free)(hmem);
        }
        return false;
    }
    true
}

/// Inserts sanitized clipboard text directly into an active `TextPrompt`, respecting its per-prompt
/// buffer cap (`64` chars for `CoopJoinAddr`, `48` chars for standard prompts) and firing a single
/// UI feedback cue. Returns the number of characters appended.
pub(crate) fn apply_pasted_text_to_state(state: &mut MenyooState, raw: &str) -> usize {
    let Some(p) = state.text_prompt.as_mut() else {
        return 0;
    };
    let max_len = text_prompt_max_len(p.kind);
    let remaining = max_len.saturating_sub(p.buffer.len());
    let clean = sanitize_clipboard_paste(raw, remaining);
    if clean.is_empty() {
        return 0;
    }
    p.buffer.push_str(&clean);
    state.dirty = true;
    sound::play(sound::MenuSound::NavUpDown);
    clean.len()
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct XInputGamepad {
    w_buttons: u16,
    b_left_trigger: u8,
    b_right_trigger: u8,
    s_thumb_lx: i16,
    s_thumb_ly: i16,
    s_thumb_rx: i16,
    s_thumb_ry: i16,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct XInputState {
    dw_packet_number: u32,
    gamepad: XInputGamepad,
}

type XInputGetStateFn = unsafe extern "system" fn(u32, *mut XInputState) -> u32;

/// Resolves the genuine unhooked `XInputGetState` export directly from `xinput1_4.dll` /
/// `xinput9_1_0.dll` / `xinput1_3.dll` via `GetProcAddress`, preferring whichever XInput DLL
/// is already loaded in the process so Menyoo never reads its own host IAT hook.
fn resolve_xinput_get_state() -> Option<XInputGetStateFn> {
    static FN: OnceLock<Option<XInputGetStateFn>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        use windows_sys::Win32::System::LibraryLoader::{
            GetModuleHandleA, GetProcAddress, LoadLibraryA,
        };
        const DLLS: [&[u8]; 3] = [
            b"xinput1_4.dll\0",
            b"xinput9_1_0.dll\0",
            b"xinput1_3.dll\0",
        ];
        // Prefer an XInput module already loaded by the host process.
        for dll in DLLS {
            let h = GetModuleHandleA(dll.as_ptr());
            if !h.is_null()
                && let Some(p) = GetProcAddress(h, b"XInputGetState\0".as_ptr())
            {
                return Some(std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    XInputGetStateFn,
                >(p));
            }
        }
        for dll in DLLS {
            let h = LoadLibraryA(dll.as_ptr());
            if !h.is_null()
                && let Some(p) = GetProcAddress(h, b"XInputGetState\0".as_ptr())
            {
                return Some(std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    XInputGetStateFn,
                >(p));
            }
        }
        None
    })
}

const JOY_RETURNALL: u32 = 0x0000_00FF;
const JOY_RETURN_BASIC: u32 = 0x0000_00C3; // X | Y | POV | BUTTONS fallback for picky HID drivers
const JOY_POVCENTERED: u32 = 0xFFFF;
/// `JOYCAPS_HASPOV` (`mmsystem.h`): set when `JOYCAPSW.wCaps` advertises a real POV hat.
/// Devices without this bit often report `dwPOV == 0`, which MUST NOT decode as D-Pad Up!
const JOYCAPS_HASPOV: u32 = 0x0010;
const SONY_VID: u16 = 0x054C;
const MICROSOFT_VID: u16 = 0x045E;

#[repr(C)]
#[derive(Clone, Copy)]
struct JoyInfoEx {
    dw_size: u32,
    dw_flags: u32,
    dw_xpos: u32,
    dw_ypos: u32,
    dw_zpos: u32,
    dw_rpos: u32,
    dw_upos: u32,
    dw_vpos: u32,
    dw_buttons: u32,
    dw_button_number: u32,
    dw_pov: u32,
    dw_reserved1: u32,
    dw_reserved2: u32,
}

impl Default for JoyInfoEx {
    fn default() -> Self {
        Self {
            dw_size: std::mem::size_of::<Self>() as u32,
            dw_flags: JOY_RETURNALL,
            dw_xpos: 32767,
            dw_ypos: 32767,
            dw_zpos: 32767,
            dw_rpos: 32767,
            dw_upos: 32767,
            dw_vpos: 32767,
            dw_buttons: 0,
            dw_button_number: 0,
            dw_pov: JOY_POVCENTERED,
            dw_reserved1: 0,
            dw_reserved2: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct JoyCapsW {
    w_mid: u16,
    w_pid: u16,
    sz_pname: [u16; 32],
    w_xmin: u32,
    w_xmax: u32,
    w_ymin: u32,
    w_ymax: u32,
    w_zmin: u32,
    w_zmax: u32,
    w_num_buttons: u32,
    w_period_min: u32,
    w_period_max: u32,
    w_rmin: u32,
    w_rmax: u32,
    w_umin: u32,
    w_umax: u32,
    w_vmin: u32,
    w_vmax: u32,
    w_caps: u32,
    w_max_axes: u32,
    w_num_axes: u32,
    w_max_buttons: u32,
    sz_reg_key: [u16; 32],
    sz_oem_vxd: [u16; 260],
}

impl Default for JoyCapsW {
    fn default() -> Self {
        // SAFETY: All-zeros is valid for plain integer/array C struct `JOYCAPSW`.
        unsafe { std::mem::zeroed() }
    }
}

type JoyGetPosExFn = unsafe extern "system" fn(u32, *mut JoyInfoEx) -> u32;
type JoyGetDevCapsWFn = unsafe extern "system" fn(usize, *mut JoyCapsW, u32) -> u32;

#[derive(Clone, Copy)]
struct WinmmJoyFns {
    get_pos_ex: JoyGetPosExFn,
    get_dev_caps_w: JoyGetDevCapsWFn,
}

fn resolve_winmm_joy() -> Option<WinmmJoyFns> {
    static FNS: OnceLock<Option<WinmmJoyFns>> = OnceLock::new();
    *FNS.get_or_init(|| unsafe {
        use windows_sys::Win32::System::LibraryLoader::{
            GetModuleHandleA, GetProcAddress, LoadLibraryA,
        };
        let mut h = GetModuleHandleA(b"winmm.dll\0".as_ptr());
        if h.is_null() {
            h = LoadLibraryA(b"winmm.dll\0".as_ptr());
        }
        if h.is_null() {
            return None;
        }
        let pos = GetProcAddress(h, b"joyGetPosEx\0".as_ptr())?;
        let caps = GetProcAddress(h, b"joyGetDevCapsW\0".as_ptr())?;
        Some(WinmmJoyFns {
            get_pos_ex: std::mem::transmute::<unsafe extern "system" fn() -> isize, JoyGetPosExFn>(
                pos,
            ),
            get_dev_caps_w: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                JoyGetDevCapsWFn,
            >(caps),
        })
    })
}

/// Classifies a WinMM/HID joystick (`JOYCAPSW.wMid`, `wPid`, and optional UTF-16 `szPname`)
/// into Xbox, PlayStation (PS5 DualSense / DualSense Edge / PS4 DualShock 4 over USB or Bluetooth),
/// or Generic DirectInput.
#[inline]
fn classify_joy_pad_with_name(mid: u16, pid: u16, pname_utf16: &[u16]) -> u8 {
    if mid == SONY_VID {
        let _known_sony = matches!(pid, 0x0CE6 | 0x0DF2 | 0x05C4 | 0x09CC | 0x0BA0);
        return PAD_KIND_PLAYSTATION;
    }
    if !pname_utf16.is_empty() {
        let end = pname_utf16
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(pname_utf16.len());
        if end > 0 {
            let name = String::from_utf16_lossy(&pname_utf16[..end]).to_ascii_lowercase();
            if name.contains("dualsense")
                || name.contains("dualshock")
                || name.contains("wireless controller")
                || name.contains("playstation")
                || name.contains("ps5")
                || name.contains("ps4")
            {
                return PAD_KIND_PLAYSTATION;
            }
        }
    }
    if mid == MICROSOFT_VID {
        PAD_KIND_XBOX
    } else {
        PAD_KIND_GENERIC
    }
}

/// Classifies a WinMM/HID joystick (`JOYCAPSW.wMid`, `wPid`) into Xbox, PlayStation, or Generic.
#[cfg(test)]
#[inline]
fn classify_joy_pad(mid: u16, pid: u16) -> u8 {
    classify_joy_pad_with_name(mid, pid, &[])
}

#[inline]
fn norm_joy_axis(raw: u32, invert: bool) -> f32 {
    const CENTER: f32 = 32767.5;
    const DZ: f32 = 0.24;
    let clamped = (raw.min(65535) as f32 - CENTER) / CENTER;
    let v = if invert { -clamped } else { clamped };
    if v.abs() <= DZ {
        0.0
    } else {
        ((v.abs() - DZ) / (1.0 - DZ)).clamp(0.0, 1.0).copysign(v)
    }
}

/// Translates a WinMM `JOYINFOEX` snapshot into Menyoo's unified `BRIDGE.pad_*` bitmask & axes.
///
/// Works identically for PS5 DualSense & PS4 DualShock 4 over BOTH USB and Bluetooth:
/// - **R1 + D-Pad Left** toggles Menyoo open/close (`0x0800 | 0x0100`).
/// - **Cross (`Bit 1`)** = Select (`0x0004`), **Circle (`Bit 2`)** = Back (`0x0008`).
/// - **L1/R1 (`Bits 4/5`)** = LB/RB (`0x0400`/`0x0800`), **Left Stick** = FreeCam/NoClip.
/// - `has_pov` MUST come from `(JOYCAPSW.wCaps & JOYCAPS_HASPOV) != 0` so non-POV HID devices
///   (analog keyboards, pedals, wheels, virtual joysticks) returning `dwPOV == 0` never phantom-scroll Up!
fn translate_joy_to_bridge(info: &JoyInfoEx, pad_kind: u8, has_pov: bool) -> (u32, u8, u8, f32, f32) {
    let b = info.dw_buttons;
    let mut mask = 0u32;

    // D-Pad from `dwPOV` (hundredths of a degree, 0 = Up, 9000 = Right, 18000 = Down, 27000 = Left),
    // strictly gated on `has_pov` (`JOYCAPS_HASPOV`) and accepting diagonals cleanly!
    if has_pov && info.dw_pov != JOY_POVCENTERED && info.dw_pov < 36000 {
        let pov = info.dw_pov;
        if pov <= 4500 || pov >= 31500 {
            mask |= 0x0040; // D-Pad Up
        }
        if (4500..=13500).contains(&pov) {
            mask |= 0x0200; // D-Pad Right
        }
        if (13500..=22500).contains(&pov) {
            mask |= 0x0080; // D-Pad Down
        }
        if (22500..=31500).contains(&pov) {
            mask |= 0x0100; // D-Pad Left
        }
    }

    let (lt, rt) = if pad_kind == PAD_KIND_PLAYSTATION {
        // Sony DualSense & DualShock 4 standard Windows HID button ordering (USB + Bluetooth):
        // Bit 0=Square, 1=Cross, 2=Circle, 3=Triangle, 4=L1, 5=R1, 6=L2, 7=R2,
        // Bit 8=Create/Share, 9=Options, 10=L3, 11=R3.
        if (b & (1 << 0)) != 0 { mask |= 0x0010; } // Square -> X
        if (b & (1 << 1)) != 0 { mask |= 0x0004; } // Cross  -> A (Select)
        if (b & (1 << 2)) != 0 { mask |= 0x0008; } // Circle -> B (Back)
        if (b & (1 << 3)) != 0 { mask |= 0x0020; } // Triangle -> Y
        if (b & (1 << 4)) != 0 { mask |= 0x0400; } // L1 -> LB
        if (b & (1 << 5)) != 0 { mask |= 0x0800; } // R1 -> RB
        if (b & (1 << 8)) != 0 { mask |= 0x0002; } // Create/Share -> Back
        if (b & (1 << 9)) != 0 { mask |= 0x0001; } // Options -> Start
        if (b & (1 << 10)) != 0 { mask |= 0x1000; } // L3
        if (b & (1 << 11)) != 0 { mask |= 0x2000; } // R3
        // Digital L2/R2 bits work identically across both USB and raw Bluetooth HID modes
        // without phantom trigger activation from uncalibrated BT axis offsets!
        let lt_v = if (b & (1 << 6)) != 0 { 255u8 } else { 0u8 };
        let rt_v = if (b & (1 << 7)) != 0 { 255u8 } else { 0u8 };
        (lt_v, rt_v)
    } else {
        // Standard DirectInput / HID gamepad button ordering (Switch Pro, Logitech, 8BitDo, etc.)
        if (b & (1 << 0)) != 0 { mask |= 0x0004; } // A (Select)
        if (b & (1 << 1)) != 0 { mask |= 0x0008; } // B (Back)
        if (b & (1 << 2)) != 0 { mask |= 0x0010; } // X
        if (b & (1 << 3)) != 0 { mask |= 0x0020; } // Y
        if (b & (1 << 4)) != 0 { mask |= 0x0400; } // LB
        if (b & (1 << 5)) != 0 { mask |= 0x0800; } // RB
        if (b & (1 << 6)) != 0 { mask |= 0x0002; } // Back
        if (b & (1 << 7)) != 0 { mask |= 0x0001; } // Start
        if (b & (1 << 8)) != 0 { mask |= 0x1000; } // L3
        if (b & (1 << 9)) != 0 { mask |= 0x2000; } // R3
        let lt_v = if (b & (1 << 10)) != 0 { 255u8 } else { 0u8 };
        let rt_v = if (b & (1 << 11)) != 0 { 255u8 } else { 0u8 };
        (lt_v, rt_v)
    };

    let lx = norm_joy_axis(info.dw_xpos, false);
    let ly = norm_joy_axis(info.dw_ypos, true);
    (mask, lt, rt, lx, ly)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PadSample {
    mask: u32,
    lt: u8,
    rt: u8,
    lx: f32,
    ly: f32,
    kind: u8,
    active: bool,
    src: u8,
}

#[inline]
fn joy_has_activity(info: &JoyInfoEx, has_pov: bool) -> bool {
    let pov_active = has_pov && info.dw_pov != JOY_POVCENTERED && info.dw_pov < 36000;
    let lx_delta = (info.dw_xpos.min(65535) as i32 - 32767).abs();
    let ly_delta = (info.dw_ypos.min(65535) as i32 - 32767).abs();
    info.dw_buttons != 0
        || pov_active
        || lx_delta > PAD_ACTIVITY_STICK_WINMM
        || ly_delta > PAD_ACTIVITY_STICK_WINMM
}

#[inline]
fn read_joy_pos_ex(get_pos_ex: JoyGetPosExFn, slot: u32) -> Option<JoyInfoEx> {
    let mut info = JoyInfoEx::default();
    // SAFETY: valid `winmm!joyGetPosEx` entrypoint and size-initialized `JoyInfoEx`.
    if unsafe { get_pos_ex(slot, &mut info) } == 0 {
        return Some(info);
    }
    // Retry with core X/Y/POV/Buttons flags for Bluetooth/HID drivers that reject extended axes.
    info = JoyInfoEx::default();
    info.dw_flags = JOY_RETURN_BASIC;
    if unsafe { get_pos_ex(slot, &mut info) } == 0 {
        return Some(info);
    }
    None
}

#[inline]
fn pad_sample_from_joy(info: &JoyInfoEx, pad_kind: u8, has_pov: bool) -> PadSample {
    let (mask, lt, rt, lx, ly) = translate_joy_to_bridge(info, pad_kind, has_pov);
    let active = joy_has_activity(info, has_pov)
        || mask != 0
        || lt >= PAD_ACTIVITY_TRIGGER_U8
        || rt >= PAD_ACTIVITY_TRIGGER_U8;
    PadSample {
        mask,
        lt,
        rt,
        lx,
        ly,
        kind: pad_kind,
        active,
        src: PAD_SRC_WINMM,
    }
}

#[inline]
fn pad_sample_from_xinput(state: &XInputState, src: u8) -> PadSample {
    let norm_axis = |v: i16| -> f32 {
        const DZ: f32 = 7849.0;
        let fv = f32::from(v);
        if fv.abs() <= DZ {
            0.0
        } else {
            ((fv.abs() - DZ) / (32767.0 - DZ)).clamp(0.0, 1.0).copysign(fv)
        }
    };
    let xb = state.gamepad.w_buttons;
    let mut mask = 0u32;
    if (xb & 0x0010) != 0 { mask |= 0x0001; } // Start (Menu)
    if (xb & 0x0020) != 0 { mask |= 0x0002; } // Back (View)
    if (xb & 0x1000) != 0 { mask |= 0x0004; } // A
    if (xb & 0x2000) != 0 { mask |= 0x0008; } // B
    if (xb & 0x4000) != 0 { mask |= 0x0010; } // X
    if (xb & 0x8000) != 0 { mask |= 0x0020; } // Y
    if (xb & 0x0001) != 0 { mask |= 0x0040; } // D-Pad Up
    if (xb & 0x0002) != 0 { mask |= 0x0080; } // D-Pad Down
    if (xb & 0x0004) != 0 { mask |= 0x0100; } // D-Pad Left
    if (xb & 0x0008) != 0 { mask |= 0x0200; } // D-Pad Right
    if (xb & 0x0100) != 0 { mask |= 0x0400; } // LB
    if (xb & 0x0200) != 0 { mask |= 0x0800; } // RB
    if (xb & 0x0040) != 0 { mask |= 0x1000; } // L3
    if (xb & 0x0080) != 0 { mask |= 0x2000; } // R3
    PadSample {
        mask,
        lt: state.gamepad.b_left_trigger,
        rt: state.gamepad.b_right_trigger,
        lx: norm_axis(state.gamepad.s_thumb_lx),
        ly: norm_axis(state.gamepad.s_thumb_ly),
        kind: PAD_KIND_XBOX,
        active: xinput_has_activity(state),
        src,
    }
}

#[inline]
fn publish_pad_sample(s: &PadSample) {
    BRIDGE.pad_kind.store(s.kind, Ordering::Relaxed);
    BRIDGE.pad_lt_u8.store(u32::from(s.lt), Ordering::Relaxed);
    BRIDGE.pad_rt_u8.store(u32::from(s.rt), Ordering::Relaxed);
    BRIDGE.pad_lx_bits.store(s.lx.to_bits(), Ordering::Relaxed);
    BRIDGE.pad_ly_bits.store(s.ly.to_bits(), Ordering::Relaxed);
    if !HOST_FEEDS_GAMEPAD.load(Ordering::Relaxed) {
        let _ = feed_gamepad_buttons_inner(s.mask, true);
    }
}

/// Lock-free ingestion of live Sony DualSense / DualShock 4 RawInput HID reports snooped by
/// `dxgi.dll!hook_get_raw_input_data` (USB + Bluetooth short/extended reports).
/// Never locks `RUNTIME` on the host input thread; arbitrated cleanly by Menyoo's 125 Hz poller.
pub fn note_raw_hid_gamepad(mask: u32, lt: u8, rt: u8, lx: f32, ly: f32, pad_kind: u8) {
    if !enabled() {
        return;
    }
    RAW_HID_PAD_MASK.store(mask, Ordering::Relaxed);
    RAW_HID_PAD_TRIGS.store(u16::from(lt) | (u16::from(rt) << 8), Ordering::Relaxed);
    RAW_HID_PAD_LX_BITS.store(lx.to_bits(), Ordering::Relaxed);
    RAW_HID_PAD_LY_BITS.store(ly.to_bits(), Ordering::Relaxed);
    RAW_HID_PAD_KIND.store(pad_kind, Ordering::Relaxed);
    RAW_HID_PAD_LAST_MS.store(monotonic_ms(), Ordering::Release);
    // Clear any post-close latched nav bits immediately when physically released on RawHID pads!
    sync_menu_close_nav_latch_release(mask);
}

/// Lock-free ingestion of live unmasked `XInputGetState` reads snooped by `dxgi.dll`'s host IAT
/// hook, ensuring local `xinput1_3.dll`/`xinput9_1_0.dll` DualSense wrappers & `XInputGetStateEx`
/// ordinal `#100` hosts work even if `System32\xinput1_4.dll` reports no device.
pub fn note_host_xinput_gamepad(w_buttons: u16, lt: u8, rt: u8, lx: i16, ly: i16) {
    if !enabled() {
        return;
    }
    HOST_XINPUT_BUTTONS.store(w_buttons, Ordering::Relaxed);
    HOST_XINPUT_TRIGS.store(u16::from(lt) | (u16::from(rt) << 8), Ordering::Relaxed);
    HOST_XINPUT_LX.store(i32::from(lx), Ordering::Relaxed);
    HOST_XINPUT_LY.store(i32::from(ly), Ordering::Relaxed);
    HOST_XINPUT_LAST_MS.store(monotonic_ms(), Ordering::Release);
}

#[inline]
fn sdl_btn_to_bridge_bit(btn: i32) -> u32 {
    match btn {
        0 => 0x0004,  // SDL_GAMEPAD_BUTTON_SOUTH (A / Cross)
        1 => 0x0008,  // SDL_GAMEPAD_BUTTON_EAST (B / Circle)
        2 => 0x0010,  // SDL_GAMEPAD_BUTTON_WEST (X / Square)
        3 => 0x0020,  // SDL_GAMEPAD_BUTTON_NORTH (Y / Triangle)
        4 => 0x0002,  // BACK / Create
        6 => 0x0001,  // START / Options
        7 => 0x1000,  // L3
        8 => 0x2000,  // R3
        9 => 0x0400,  // LB / L1
        10 => 0x0800, // RB / R1
        11 => 0x0040, // DPAD_UP
        12 => 0x0080, // DPAD_DOWN
        13 => 0x0100, // DPAD_LEFT
        14 => 0x0200, // DPAD_RIGHT
        _ => 0,
    }
}

/// Lock-free ingestion of live unmasked `SDL_GetGamepadButton` / `SDL_PollEvent` button states
/// snooped by `dxgi.dll` on SDL3/SDL2 hosts (so PS5 DualSense / DS4 / Xbox controllers handled
/// via `SDL3.dll` open & navigate Menyoo seamlessly!).
pub fn note_host_sdl_gamepad_button(btn: i32, pressed: bool) {
    if !enabled() || !(0..=14).contains(&btn) {
        return;
    }
    let raw_bit = 1u32 << (btn as u32);
    let bridge_bit = sdl_btn_to_bridge_bit(btn);
    if pressed {
        HOST_SDL_RAW_MASK.fetch_or(raw_bit, Ordering::Relaxed);
        if bridge_bit != 0 {
            HOST_SDL_BUTTONS.fetch_or(bridge_bit, Ordering::Relaxed);
        }
    } else {
        HOST_SDL_RAW_MASK.fetch_and(!raw_bit, Ordering::Relaxed);
        if bridge_bit != 0 {
            HOST_SDL_BUTTONS.fetch_and(!bridge_bit, Ordering::Relaxed);
        }
        // Clear any close-release latch bit immediately when the user physically releases the button.
        MENU_NAV_CLOSE_SDL_HELD.fetch_and(!raw_bit, Ordering::Relaxed);
    }
    HOST_SDL_LAST_MS.store(monotonic_ms(), Ordering::Release);
}

fn read_fresh_host_sdl_sample(now_ms: u64) -> Option<PadSample> {
    let last = HOST_SDL_LAST_MS.load(Ordering::Acquire);
    if last == 0 {
        return None;
    }
    if now_ms.saturating_sub(last) > HOST_SDL_STALE_MS {
        // Actively clear stale snooped SDL buttons on hot-unplug / BT timeout so reconnects start clean.
        clear_host_sdl_gamepad();
        return None;
    }
    let mask = HOST_SDL_BUTTONS.load(Ordering::Relaxed);
    let kind = if JOY_ACTIVE_KIND.load(Ordering::Relaxed) == PAD_KIND_PLAYSTATION
        || BRIDGE.pad_kind.load(Ordering::Relaxed) == PAD_KIND_PLAYSTATION
    {
        PAD_KIND_PLAYSTATION
    } else {
        PAD_KIND_XBOX
    };
    Some(PadSample {
        mask,
        lt: 0,
        rt: 0,
        lx: 0.0,
        ly: 0.0,
        kind,
        active: mask != 0,
        src: PAD_SRC_HOST_SDL,
    })
}

fn read_fresh_raw_hid_sample(now_ms: u64) -> Option<PadSample> {
    let last = RAW_HID_PAD_LAST_MS.load(Ordering::Acquire);
    if last == 0 {
        return None;
    }
    if now_ms.saturating_sub(last) > RAW_HID_STALE_MS {
        RAW_HID_PAD_MASK.store(0, Ordering::Relaxed);
        RAW_HID_PAD_TRIGS.store(0, Ordering::Relaxed);
        RAW_HID_PAD_LX_BITS.store(0.0f32.to_bits(), Ordering::Relaxed);
        RAW_HID_PAD_LY_BITS.store(0.0f32.to_bits(), Ordering::Relaxed);
        RAW_HID_PAD_LAST_MS.store(0, Ordering::Release);
        return None;
    }
    let mask = RAW_HID_PAD_MASK.load(Ordering::Relaxed);
    let trigs = RAW_HID_PAD_TRIGS.load(Ordering::Relaxed);
    let lt = (trigs & 0xFF) as u8;
    let rt = (trigs >> 8) as u8;
    let lx = f32::from_bits(RAW_HID_PAD_LX_BITS.load(Ordering::Relaxed));
    let ly = f32::from_bits(RAW_HID_PAD_LY_BITS.load(Ordering::Relaxed));
    let kind = RAW_HID_PAD_KIND.load(Ordering::Relaxed);
    let active = mask != 0
        || lt >= PAD_ACTIVITY_TRIGGER_U8
        || rt >= PAD_ACTIVITY_TRIGGER_U8
        || lx.abs() >= PAD_ACTIVITY_STICK_NORM
        || ly.abs() >= PAD_ACTIVITY_STICK_NORM;
    Some(PadSample {
        mask,
        lt,
        rt,
        lx,
        ly,
        kind,
        active,
        src: PAD_SRC_RAW_HID,
    })
}

fn read_fresh_host_xinput_sample(now_ms: u64) -> Option<PadSample> {
    let last = HOST_XINPUT_LAST_MS.load(Ordering::Acquire);
    if last == 0 {
        return None;
    }
    if now_ms.saturating_sub(last) > HOST_XINPUT_STALE_MS {
        HOST_XINPUT_BUTTONS.store(0, Ordering::Relaxed);
        HOST_XINPUT_TRIGS.store(0, Ordering::Relaxed);
        HOST_XINPUT_LX.store(0, Ordering::Relaxed);
        HOST_XINPUT_LY.store(0, Ordering::Relaxed);
        HOST_XINPUT_LAST_MS.store(0, Ordering::Release);
        return None;
    }
    let trigs = HOST_XINPUT_TRIGS.load(Ordering::Relaxed);
    let state = XInputState {
        dw_packet_number: 0,
        gamepad: XInputGamepad {
            w_buttons: HOST_XINPUT_BUTTONS.load(Ordering::Relaxed),
            b_left_trigger: (trigs & 0xFF) as u8,
            b_right_trigger: (trigs >> 8) as u8,
            s_thumb_lx: HOST_XINPUT_LX.load(Ordering::Relaxed).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
            s_thumb_ly: HOST_XINPUT_LY.load(Ordering::Relaxed).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
            s_thumb_rx: 0,
            s_thumb_ry: 0,
        },
    };
    Some(pad_sample_from_xinput(&state, PAD_SRC_HOST_XINPUT))
}

/// Deterministic multi-controller arbitrator:
/// 1. Any controller with live input activity immediately wins (never blocked by an idle Xbox /
///    ViGEm / Steam virtual XInput pad or stale idle WinMM slot!).
/// 2. When all connected pads are idle, keeps the sticky `last_active_src` so button release edges
///    and PlayStation/Xbox glyphs stay rock-steady with zero flicker.
fn choose_winning_pad_sample(
    direct_xinput: Option<PadSample>,
    host_xinput: Option<PadSample>,
    winmm: Option<PadSample>,
    raw_hid: Option<PadSample>,
    host_sdl: Option<PadSample>,
    last_active_src: u8,
) -> Option<PadSample> {
    // 1. Active input always wins: RawHID PS > WinMM PS > Host SDL > Direct XInput > Host XInput > WinMM Generic.
    if let Some(s) = raw_hid.filter(|s| s.active) {
        return Some(s);
    }
    if let Some(s) = winmm.filter(|s| s.active && s.kind == PAD_KIND_PLAYSTATION) {
        return Some(s);
    }
    if let Some(s) = host_sdl.filter(|s| s.active) {
        return Some(s);
    }
    if let Some(s) = direct_xinput.filter(|s| s.active) {
        return Some(s);
    }
    if let Some(s) = host_xinput.filter(|s| s.active) {
        return Some(s);
    }
    if let Some(s) = winmm.filter(|s| s.active) {
        return Some(s);
    }

    // 2. All connected controllers are idle: keep whichever backend was last active.
    let candidates = [raw_hid, winmm, host_sdl, direct_xinput, host_xinput];
    if last_active_src != PAD_SRC_NONE
        && let Some(sticky) = candidates
            .into_iter()
            .flatten()
            .find(|s| s.src == last_active_src)
    {
        return Some(sticky);
    }

    // 3. Initial idle priority: RawHID PS > WinMM PS > Host SDL > Direct XInput > Host XInput > WinMM Generic.
    if let Some(s) = raw_hid {
        return Some(s);
    }
    if let Some(s) = winmm.filter(|s| s.kind == PAD_KIND_PLAYSTATION) {
        return Some(s);
    }
    if let Some(s) = host_sdl {
        return Some(s);
    }
    if let Some(s) = direct_xinput {
        return Some(s);
    }
    if let Some(s) = host_xinput {
        return Some(s);
    }
    winmm
}

/// Polls native PS5 DualSense, PS4 DualShock 4, and generic DirectInput/HID pads via `winmm.dll`.
/// - 1 Hz backoff when no WinMM pad is connected (`0.00 ms` idle for KB+M users).
/// - Full 125 Hz polling (`1` call) on the active slot once connected.
/// - 4 Hz background check across slots `0..15` ONLY while the current WinMM slot is idle, so
///   switching DualSense between USB and Bluetooth (or having an idle keyboard/virtual joystick on
///   slot 0) immediately switches onto the active DualSense slot on the very first button press!
fn poll_winmm_sample(now_ms: u64, skip_xbox_slots: bool) -> Option<PadSample> {
    let joy = resolve_winmm_joy()?;

    let probe_slot_caps = |slot: u32| -> (u8, bool) {
        let mut caps = JoyCapsW::default();
        if unsafe {
            (joy.get_dev_caps_w)(slot as usize, &mut caps, std::mem::size_of::<JoyCapsW>() as u32)
        } == 0
        {
            let kind = classify_joy_pad_with_name(caps.w_mid, caps.w_pid, &caps.sz_pname);
            let has_pov = (caps.w_caps & JOYCAPS_HASPOV) != 0;
            (kind, has_pov)
        } else {
            (PAD_KIND_GENERIC, false)
        }
    };

    // Fast path: poll the already-connected WinMM/DualSense slot directly at 125 Hz (1 call).
    let active_slot = JOY_ACTIVE_SLOT.load(Ordering::Relaxed);
    if active_slot >= 0 {
        let active_u32 = active_slot as u32;
        if let Some(info) = read_joy_pos_ex(joy.get_pos_ex, active_u32) {
            let kind = JOY_ACTIVE_KIND.load(Ordering::Relaxed);
            let has_pov = JOY_ACTIVE_HAS_POV.load(Ordering::Relaxed);
            let allowed = !skip_xbox_slots || kind != PAD_KIND_XBOX;
            if allowed {
                let sample = pad_sample_from_joy(&info, kind, has_pov);
                if sample.active {
                    return Some(sample);
                }
                // Current WinMM slot is idle: check other slots at 4 Hz (250 ms) to escape stale
                // BT/USB slot-0 zombies or idle generic HID devices (e.g. analog keyboards / vJoy)!
                let last_probe = JOY_LAST_PROBE_MS.load(Ordering::Relaxed);
                if now_ms.saturating_sub(last_probe) >= JOY_IDLE_RESCAN_MS {
                    JOY_LAST_PROBE_MS.store(now_ms, Ordering::Relaxed);
                    let mut upgrade_ps: Option<(i32, bool, PadSample)> = None;
                    for slot in 0u32..16u32 {
                        if slot == active_u32 {
                            continue;
                        }
                        let Some(other_info) = read_joy_pos_ex(joy.get_pos_ex, slot) else {
                            continue;
                        };
                        let (other_kind, other_has_pov) = probe_slot_caps(slot);
                        if skip_xbox_slots && other_kind == PAD_KIND_XBOX {
                            continue;
                        }
                        let other_sample = pad_sample_from_joy(&other_info, other_kind, other_has_pov);
                        if other_sample.active {
                            JOY_ACTIVE_SLOT.store(slot as i32, Ordering::Relaxed);
                            JOY_ACTIVE_KIND.store(other_kind, Ordering::Relaxed);
                            JOY_ACTIVE_HAS_POV.store(other_has_pov, Ordering::Relaxed);
                            return Some(other_sample);
                        }
                        if kind != PAD_KIND_PLAYSTATION
                            && other_kind == PAD_KIND_PLAYSTATION
                            && upgrade_ps.is_none()
                        {
                            upgrade_ps = Some((slot as i32, other_has_pov, other_sample));
                        }
                    }
                    if let Some((ps_slot, ps_has_pov, ps_sample)) = upgrade_ps {
                        JOY_ACTIVE_SLOT.store(ps_slot, Ordering::Relaxed);
                        JOY_ACTIVE_KIND.store(PAD_KIND_PLAYSTATION, Ordering::Relaxed);
                        JOY_ACTIVE_HAS_POV.store(ps_has_pov, Ordering::Relaxed);
                        return Some(ps_sample);
                    }
                }
                return Some(sample);
            }
        }
        JOY_ACTIVE_SLOT.store(-1, Ordering::Relaxed);
        JOY_ACTIVE_HAS_POV.store(false, Ordering::Relaxed);
        JOY_LAST_PROBE_MS.store(now_ms, Ordering::Relaxed);
    }

    // Disconnected backoff: probe WinMM slots at 1 Hz (1000 ms) so KB+M users incur ~0.00 ms!
    let last_probe = JOY_LAST_PROBE_MS.load(Ordering::Relaxed);
    if !should_probe_xinput_slot(false, last_probe, now_ms) {
        return None;
    }
    JOY_LAST_PROBE_MS.store(now_ms, Ordering::Relaxed);

    let mut active_generic: Option<(i32, u8, bool, PadSample)> = None;
    let mut idle_ps: Option<(i32, bool, PadSample)> = None;
    let mut idle_generic: Option<(i32, u8, bool, PadSample)> = None;
    for slot in 0u32..16u32 {
        let Some(info) = read_joy_pos_ex(joy.get_pos_ex, slot) else {
            continue;
        };
        let (kind, has_pov) = probe_slot_caps(slot);
        if skip_xbox_slots && kind == PAD_KIND_XBOX {
            continue;
        }
        let sample = pad_sample_from_joy(&info, kind, has_pov);
        // Priority 1: Active PlayStation DualSense / DS4 wins immediately!
        if sample.active && kind == PAD_KIND_PLAYSTATION {
            JOY_ACTIVE_SLOT.store(slot as i32, Ordering::Relaxed);
            JOY_ACTIVE_KIND.store(kind, Ordering::Relaxed);
            JOY_ACTIVE_HAS_POV.store(has_pov, Ordering::Relaxed);
            return Some(sample);
        }
        if sample.active && active_generic.is_none() {
            active_generic = Some((slot as i32, kind, has_pov, sample));
        } else if kind == PAD_KIND_PLAYSTATION && idle_ps.is_none() {
            idle_ps = Some((slot as i32, has_pov, sample));
        } else if idle_generic.is_none() {
            idle_generic = Some((slot as i32, kind, has_pov, sample));
        }
    }

    if let Some((slot, kind, has_pov, sample)) = active_generic {
        JOY_ACTIVE_SLOT.store(slot, Ordering::Relaxed);
        JOY_ACTIVE_KIND.store(kind, Ordering::Relaxed);
        JOY_ACTIVE_HAS_POV.store(has_pov, Ordering::Relaxed);
        return Some(sample);
    }
    if let Some((slot, has_pov, sample)) = idle_ps {
        JOY_ACTIVE_SLOT.store(slot, Ordering::Relaxed);
        JOY_ACTIVE_KIND.store(PAD_KIND_PLAYSTATION, Ordering::Relaxed);
        JOY_ACTIVE_HAS_POV.store(has_pov, Ordering::Relaxed);
        return Some(sample);
    }
    if let Some((slot, kind, has_pov, sample)) = idle_generic {
        JOY_ACTIVE_SLOT.store(slot, Ordering::Relaxed);
        JOY_ACTIVE_KIND.store(kind, Ordering::Relaxed);
        JOY_ACTIVE_HAS_POV.store(has_pov, Ordering::Relaxed);
        return Some(sample);
    }
    None
}

#[inline]
fn should_probe_xinput_slot(connected: bool, last_probe_ms: u64, now_ms: u64) -> bool {
    connected
        || last_probe_ms == 0
        || now_ms.saturating_sub(last_probe_ms) >= XINPUT_DISCONNECTED_REPROBE_MS
}

#[inline]
fn xinput_has_activity(state: &XInputState) -> bool {
    let gp = &state.gamepad;
    gp.w_buttons != 0
        || gp.b_left_trigger >= PAD_ACTIVITY_TRIGGER_U8
        || gp.b_right_trigger >= PAD_ACTIVITY_TRIGGER_U8
        || gp.s_thumb_lx.unsigned_abs() > PAD_ACTIVITY_STICK_I16
        || gp.s_thumb_ly.unsigned_abs() > PAD_ACTIVITY_STICK_I16
}

fn poll_xinput_analog(focused: bool) {
    if !focused {
        if BRIDGE.pad_connected.load(Ordering::Relaxed)
            || BRIDGE.pad_lt_u8.load(Ordering::Relaxed) != 0
            || BRIDGE.pad_rt_u8.load(Ordering::Relaxed) != 0
        {
            BRIDGE.pad_lt_u8.store(0, Ordering::Relaxed);
            BRIDGE.pad_rt_u8.store(0, Ordering::Relaxed);
            BRIDGE.pad_lx_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
            BRIDGE.pad_ly_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        }
        return;
    }
    let now_ms = monotonic_ms();
    let mut direct_xinput: Option<PadSample> = None;

    if let Some(get_state) = resolve_xinput_get_state() {
        let mut state = XInputState::default();

        // Pass 1: Poll already-connected XInput slot(s) at full 125 Hz; pick first active slot
        // (or keep first connected idle slot so an idle virtual Xbox pad never blocks DualSense!).
        for idx in 0..4usize {
            if XINPUT_CONNECTED[idx].load(Ordering::Relaxed) {
                // SAFETY: valid XInputGetState entrypoint & initialized `XInputState` buffer.
                if unsafe { get_state(idx as u32, &mut state) } == 0 {
                    let s = pad_sample_from_xinput(&state, PAD_SRC_XINPUT);
                    if s.active {
                        direct_xinput = Some(s);
                        break;
                    }
                    if direct_xinput.is_none() {
                        direct_xinput = Some(s);
                    }
                } else {
                    XINPUT_CONNECTED[idx].store(false, Ordering::Relaxed);
                    XINPUT_LAST_PROBE_MS[idx].store(now_ms, Ordering::Relaxed);
                    // Clear any held-button latches belonging to this disconnected slot immediately!
                    PAD_CAPTURE_XINPUT_HELD[idx].store(0, Ordering::Relaxed);
                    MENU_NAV_CLOSE_XINPUT_HELD[idx].store(0, Ordering::Relaxed);
                    maybe_clear_pad_capture_close_latch();
                }
            }
        }

        // Pass 2: Stagger disconnected XInput probes (at most 1 slot every 250 ms = 1 Hz/slot)
        // so KB+M / PlayStation-only users never hit a 4-slot back-to-back XInput driver stall!
        let last_stagger = XINPUT_LAST_DISCONN_TICK_MS.load(Ordering::Relaxed);
        if !direct_xinput.is_some_and(|s| s.active)
            && (last_stagger == 0 || now_ms.saturating_sub(last_stagger) >= XINPUT_DISCONNECTED_STAGGER_MS)
        {
            let start = XINPUT_NEXT_DISCONN_SLOT.load(Ordering::Relaxed) & 3;
            for step in 0..4usize {
                let idx = (start + step) & 3;
                if XINPUT_CONNECTED[idx].load(Ordering::Relaxed) {
                    continue;
                }
                let last = XINPUT_LAST_PROBE_MS[idx].load(Ordering::Relaxed);
                if !should_probe_xinput_slot(false, last, now_ms) {
                    continue;
                }
                XINPUT_LAST_PROBE_MS[idx].store(now_ms, Ordering::Relaxed);
                XINPUT_LAST_DISCONN_TICK_MS.store(now_ms, Ordering::Relaxed);
                XINPUT_NEXT_DISCONN_SLOT.store((idx + 1) & 3, Ordering::Relaxed);
                // SAFETY: valid XInputGetState entrypoint & initialized `XInputState` buffer.
                if unsafe { get_state(idx as u32, &mut state) } == 0 {
                    XINPUT_CONNECTED[idx].store(true, Ordering::Relaxed);
                    let s = pad_sample_from_xinput(&state, PAD_SRC_XINPUT);
                    if s.active || direct_xinput.is_none() {
                        direct_xinput = Some(s);
                    }
                }
                break;
            }
        }
    }

    // Fresh RawInput Sony HID (DualSense/DS4 USB + Bluetooth), Host-Snooped SDL3/SDL2, &
    // Host-Snooped XInput snapshots populated lock-free by `dxgi.dll` IAT hooks (0 syscalls here!).
    let raw_hid = read_fresh_raw_hid_sample(now_ms);
    let host_sdl = read_fresh_host_sdl_sample(now_ms);
    let host_xinput = if direct_xinput.is_some_and(|s| s.active) {
        None
    } else {
        read_fresh_host_xinput_sample(now_ms)
    };

    // Pass 3: Native PS5 DualSense / PS4 DualShock 4 / Generic DirectInput (`winmm.dll`) over
    // USB and Bluetooth. ALWAYS allowed to probe/read whenever XInput, RawHID & SDL are idle so an
    // idle virtual Xbox / ViGEm / Steam XInput port can NEVER deadlock DualSense!
    let skip_winmm = direct_xinput.is_some_and(|s| s.active)
        || raw_hid.is_some_and(|s| s.active)
        || host_sdl.is_some_and(|s| s.active);
    let any_xinput_connected = direct_xinput.is_some() || host_xinput.is_some();
    let winmm = if skip_winmm {
        None
    } else {
        poll_winmm_sample(now_ms, any_xinput_connected)
    };

    let last_src = LAST_ACTIVE_PAD_SRC.load(Ordering::Relaxed);
    if let Some(winner) = choose_winning_pad_sample(
        direct_xinput,
        host_xinput,
        winmm,
        raw_hid,
        host_sdl,
        last_src,
    ) {
        if winner.active {
            LAST_ACTIVE_PAD_SRC.store(winner.src, Ordering::Relaxed);
        }
        publish_pad_sample(&winner);
        return;
    }

    if BRIDGE.pad_connected.load(Ordering::Relaxed) {
        BRIDGE.pad_lt_u8.store(0, Ordering::Relaxed);
        BRIDGE.pad_rt_u8.store(0, Ordering::Relaxed);
        BRIDGE.pad_lx_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        BRIDGE.pad_ly_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        if !HOST_FEEDS_GAMEPAD.load(Ordering::Relaxed) {
            // Full hot-unplug / Bluetooth-disconnect cleanup: zero latches & repeat state so
            // unplugging a controller mid-press can NEVER stick a button or phantom-scroll on reconnect!
            PAD_TOGGLE_CHORD_ACTIVE.store(false, Ordering::Relaxed);
            PAD_PREV_OPEN.store(false, Ordering::Relaxed);
            LAST_ACTIVE_PAD_SRC.store(PAD_SRC_NONE, Ordering::Relaxed);
            PAD_TIMER_NEEDS_SYNC.store(true, Ordering::Relaxed);
            clear_menu_close_nav_latch();
            clear_pad_capture_close_latch();
            if let Ok(mut pt) = PAD_TIMER.try_lock() {
                pt.reset_held();
            }
            let _ = feed_gamepad_buttons_inner(0, false);
        }
    }
}

/// Returns `true` only when the canvas cursor actually moved (`>= 2 px`) or a click/scroll fired,
/// so a stationary mouse parked over the menu never steals selection from D-Pad or Arrow keys.
#[inline]
fn mouse_hover_should_dispatch(
    prev_cx: i32,
    prev_cy: i32,
    cx: i32,
    cy: i32,
    left_click: bool,
    right_click: bool,
    wheel: i32,
) -> bool {
    if left_click || right_click || wheel != 0 {
        return true;
    }
    if prev_cx == i32::MIN || prev_cy == i32::MIN {
        return false;
    }
    (cx - prev_cx).abs() >= 2 || (cy - prev_cy).abs() >= 2
}

/// Maps a client-area cursor coordinate `(pt_x, pt_y)` inside a window of client size `(cw, ch)`
/// to Menyoo's `1920x1080` logical canvas. Safely rejects minimized / degenerate windows (`<= 0`)
/// and out-of-bounds coordinates (including negative multi-monitor coordinates) while clamping
/// high-DPI / ultrawide edge rounding strictly inside `0..CANVAS_W` × `0..CANVAS_H`.
#[inline]
fn map_client_point_to_canvas(pt_x: i32, pt_y: i32, cw: i32, ch: i32) -> Option<(i32, i32)> {
    if cw <= 0 || ch <= 0 || pt_x < 0 || pt_y < 0 || pt_x >= cw || pt_y >= ch {
        return None;
    }
    let cx = (((pt_x as f64) * (CANVAS_W as f64)) / (cw as f64)) as i32;
    let cy = (((pt_y as f64) * (CANVAS_H as f64)) / (ch as f64)) as i32;
    Some((
        cx.clamp(0, CANVAS_W as i32 - 1),
        cy.clamp(0, CANVAS_H as i32 - 1),
    ))
}

/// Starts a lightweight 120 Hz keyboard poller so Menyoo responds instantaneously
/// even if DirectX 12 is currently loading or running at low FPS.
#[inline]
fn ensure_input_thread() {
    if INPUT_THREAD_STARTED.load(Ordering::Relaxed) {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        INPUT_THREAD_STARTED.store(true, Ordering::Release);
        let _ = std::thread::Builder::new()
            .name("menyoo-dx12-input".into())
            .spawn(|| {
                loop {
                    poll_keyboard_now();
                    std::thread::sleep(Duration::from_millis(8));
                }
            });
    });
}

/// Computes the normalized Cinema FreeCam roll axis (`-1` = Q / LB / L1 left, `0` = neutral,
/// `+1` = E / RB / R1 right), suppressing `RB`/`R1` whenever `D-Pad Left` is held for the toggle chord.
#[inline]
fn compute_freecam_roll_input(q_down: bool, e_down: bool, pad_buttons: u32) -> i8 {
    const PAD_LEFT: u32 = 0x0100;
    const PAD_LB: u32 = 0x0400;
    const PAD_RB: u32 = 0x0800;
    let lb = (pad_buttons & PAD_LB) != 0;
    let rb = (pad_buttons & PAD_RB) != 0 && (pad_buttons & PAD_LEFT) == 0;
    let left = q_down || lb;
    let right = e_down || rb;
    if left && !right {
        -1
    } else if right && !left {
        1
    } else {
        0
    }
}

/// Returns the live Cinema FreeCam / Photo Cam roll input (`-1` = Q/LB/L1 CCW, `0` = neutral, `+1` = E/RB/R1 CW).
#[inline]
pub fn freecam_roll_input() -> i8 {
    BRIDGE.freecam_roll_input.load(Ordering::Relaxed)
}

/// Polls keyboard & mouse controls when our window is focused.
fn poll_keyboard_now() {
    if !enabled() {
        return;
    }
    if PENDING_FOCUS_RESET.swap(false, Ordering::AcqRel) {
        // `notify_focus_lost()` already cleared transient capture/close latches synchronously;
        // do not wipe a newly armed latch 8 ms later if focus returned immediately!
        reset_focus_input_state(false);
    }
    let now_ms = monotonic_ms();
    let wnd_reload = PENDING_WNDPROC_RELOAD.swap(false, Ordering::AcqRel);
    let wnd_open = PENDING_WNDPROC_OPEN.swap(false, Ordering::AcqRel);

    let hwnd = unsafe { GetForegroundWindow() };
    let mut pid = 0u32;
    let fg_tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid != std::process::id() {
        if WAS_FOCUSED.swap(false, Ordering::AcqRel) {
            reset_focus_input_state(true);
        }
        if wnd_reload || wnd_open {
            let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
            if wnd_reload {
                rt.state.hot_reload_all();
                rt.renderer.clear_preview_cache();
            }
            let last_poll = LAST_POLL_OPEN_MS.load(Ordering::Relaxed);
            if wnd_open && (last_poll == 0 || now_ms.saturating_sub(last_poll) >= 160) {
                LAST_WNDPROC_OPEN_MS.store(now_ms, Ordering::Relaxed);
                rt.state.toggle_open(false);
                rt.timer.was_open = false;
                rt.timer.reset_held();
            }
            sync_capture_flags(&rt.state);
        }
        if BRIDGE.freecam_roll_input.load(Ordering::Relaxed) != 0 {
            BRIDGE.freecam_roll_input.store(0, Ordering::Relaxed);
        }
        poll_xinput_analog(false);
        return;
    }
    WAS_FOCUSED.store(true, Ordering::Release);
    poll_xinput_analog(true);

    let open_vk = BRIDGE.open_vk.load(Ordering::Relaxed) as i32;
    let open_raw = open_vk != 0 && key_down(open_vk);
    let ctrl = open_raw && key_down(0x11); // Only query VK_CONTROL when open_vk is held!

    // Hot-reload `menyooConfig.ini`, `rvas.json`, `Favourites.ini`, and `Sounds/*.wav` on Ctrl + OpenKey!
    let reload_chord = ctrl && open_raw;
    let trigger_reload =
        (reload_chord && !PREV_RELOAD.swap(reload_chord, Ordering::Relaxed)) || wnd_reload;

    let open = open_raw && !ctrl;
    let was_open_key = PREV_OPEN_KEY.swap(open, Ordering::Relaxed);
    let open_rising = open && !was_open_key;
    let last_wnd = LAST_WNDPROC_OPEN_MS.load(Ordering::Relaxed);
    let poll_suppressed_by_wnd =
        open_rising && last_wnd != 0 && now_ms.saturating_sub(last_wnd) < 160;
    let effective_poll_open = if poll_suppressed_by_wnd { false } else { open };
    if open_rising && !poll_suppressed_by_wnd {
        LAST_POLL_OPEN_MS.store(now_ms, Ordering::Relaxed);
    }
    let last_poll = LAST_POLL_OPEN_MS.load(Ordering::Relaxed);
    let wnd_open_fallback = wnd_open
        && !open_raw
        && !was_open_key
        && (last_poll == 0 || now_ms.saturating_sub(last_poll) >= 160);
    if wnd_open_fallback {
        LAST_WNDPROC_OPEN_MS.store(now_ms, Ordering::Relaxed);
    }

    let f6_down = key_down(0x75); // VK_F6
    let trigger_f6 = f6_down && !PREV_F6.swap(f6_down, Ordering::Relaxed);
    if !f6_down {
        PREV_F6.store(false, Ordering::Relaxed);
    }

    let menu_open = BRIDGE.menu_open.load(Ordering::Acquire);
    let capture_active = full_keyboard_capture_active();

    // Closed-menu fast path: skip all 12 nav-key syscalls AND never lock `RUNTIME` at 125 Hz
    // unless the open key (press/release), hot-reload, or a closed-menu hotkey actually fired!
    if !menu_open && !capture_active {
        KEY_TIMER_NEEDS_SYNC.store(true, Ordering::Relaxed);
        let cam_roll_active = (hook::active_loop_mask_ex() & hook::LOOP_EX_DETACHED_CAM) != 0
            || (hook::active_loop_mask() & hook::LOOP_FREECAM_NOCLIP) != 0;
        if cam_roll_active {
            let roll = compute_freecam_roll_input(
                key_down(0x51), // VK 'Q'
                key_down(0x45), // VK 'E'
                BRIDGE.pad_buttons.load(Ordering::Relaxed),
            );
            BRIDGE.freecam_roll_input.store(roll, Ordering::Relaxed);
        } else if BRIDGE.freecam_roll_input.load(Ordering::Relaxed) != 0 {
            BRIDGE.freecam_roll_input.store(0, Ordering::Relaxed);
        }

        let fc_tog_vk = BRIDGE.fc_toggle_vk.load(Ordering::Relaxed) as i32;
        let fc_down = fc_tog_vk != 0 && key_down(fc_tog_vk);
        let trigger_fc = fc_down && !PREV_FC_TOG.swap(fc_down, Ordering::Relaxed);
        if !fc_down {
            PREV_FC_TOG.store(false, Ordering::Relaxed);
        }

        let mut quick_triggered: Option<u8> = None;
        if QUICK_HOTKEYS_ACTIVE.load(Ordering::Relaxed) {
            let alt = key_down(0x12);
            if alt {
                let mut prev_bits = PREV_QUICK_BITS.load(Ordering::Relaxed);
                for (i, vk) in [(0u32, 0x48), (1, 0x42), (2, 0x56), (3, 0x54)] {
                    let bit = 1u32 << i;
                    let down = key_down(vk);
                    if down && (prev_bits & bit) == 0 && quick_triggered.is_none() {
                        quick_triggered = Some(i as u8);
                    }
                    if down {
                        prev_bits |= bit;
                    } else {
                        prev_bits &= !bit;
                    }
                }
                PREV_QUICK_BITS.store(prev_bits, Ordering::Relaxed);
            } else if PREV_QUICK_BITS.load(Ordering::Relaxed) != 0 {
                PREV_QUICK_BITS.store(0, Ordering::Relaxed);
            }
        }

        if !trigger_reload
            && !effective_poll_open
            && !was_open_key
            && !wnd_open_fallback
            && !trigger_f6
            && !trigger_fc
            && quick_triggered.is_none()
        {
            if PENDING_WHEEL.load(Ordering::Relaxed) != 0 {
                PENDING_WHEEL.store(0, Ordering::Relaxed);
            }
            return;
        }

        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
        if trigger_reload {
            rt.state.hot_reload_all();
            rt.renderer.clear_preview_cache();
        }
        if trigger_f6 {
            let shift_held = key_down(0x10);
            if shift_held || !rt.state.is_open {
                rt.state.trigger_waypoint_hotkey(shift_held);
            }
        }
        if trigger_fc && !rt.state.is_open {
            rt.state.trigger_freecam_toggle_hotkey();
        }
        if let Some(qidx) = quick_triggered && !rt.state.is_open && rt.state.cfg.quick_hotkeys {
            rt.state.run_quick_hotkey(qidx);
        }
        if wnd_open_fallback {
            rt.state.toggle_open(false);
            rt.timer.prev_open = false;
            rt.timer.was_open = false;
            rt.timer.reset_held();
            KEY_TIMER_NEEDS_SYNC.store(true, Ordering::Relaxed);
        } else if effective_poll_open || was_open_key {
            let Runtime { state, timer, .. } = &mut *rt;
            timer.step(
                effective_poll_open,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
                &KEY_TIMER_NEEDS_SYNC,
                state,
            );
        }
        sync_capture_flags(&rt.state);
        return;
    }

    if BRIDGE.freecam_roll_input.load(Ordering::Relaxed) != 0 {
        BRIDGE.freecam_roll_input.store(0, Ordering::Relaxed);
    }

    let up = key_down(0x26) || key_down(0x68); // Up Arrow / Numpad 8
    let down = key_down(0x28) || key_down(0x62); // Down Arrow / Numpad 2
    let left = key_down(0x25) || key_down(0x64); // Left Arrow / Numpad 4
    let right = key_down(0x27) || key_down(0x66); // Right Arrow / Numpad 6
    let select = key_down(0x0D) || key_down(0x65); // Enter / Numpad 5
    let back = key_down(0x08) || key_down(0x60); // Backspace / Numpad 0

    let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
    if trigger_reload {
        rt.state.hot_reload_all();
        rt.renderer.clear_preview_cache();
    }

    // 0. If awaiting a live "Press Any Key" FreeCam keybind capture, wait for Enter release
    //    then capture the very next pressed key (Esc cancels, Backspace clears to None)!
    if rt.state.pending_rebind.is_some() {
        if REBIND_WAIT_RELEASE.load(Ordering::Relaxed) {
            if !key_down(0x0D) && !key_down(0x65) && !key_down(0x01) {
                REBIND_WAIT_RELEASE.store(false, Ordering::Relaxed);
            }
            sync_capture_flags(&rt.state);
            return;
        }
        if key_down(0x1B) {
            REBIND_WAIT_RELEASE.store(true, Ordering::Relaxed);
            arm_capture_close_latch(0x1B);
            rt.state.cancel_rebind();
            sync_capture_flags(&rt.state);
            return;
        }
        if key_down(0x08) {
            REBIND_WAIT_RELEASE.store(true, Ordering::Relaxed);
            arm_capture_close_latch(0x08);
            rt.state.finish_rebind(0);
            sync_capture_flags(&rt.state);
            return;
        }
        // Never accidentally bind `Alt` or `Tab` during an OS `Alt+Tab` task switch!
        let alt_tab_chord = key_down(0x12) && key_down(0x09);
        // Scan all standard keyboard virtual-key codes (skip mouse buttons 0x01..0x06, Enter, Esc, Backspace).
        const CANDIDATE_VKS: &[u8] = &[
            0x09, 0x10, 0x11, 0x12, 0x14, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28,
            0x2D, 0x2E, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x41, 0x42,
            0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D, 0x4E, 0x4F, 0x50,
            0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x60, 0x61, 0x62, 0x63,
            0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6D, 0x6F, 0x70, 0x71, 0x72, 0x73,
            0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x7B,
        ];
        for &vk in CANDIDATE_VKS {
            if alt_tab_chord && matches!(vk, 0x09 | 0x12) {
                continue;
            }
            if key_down(i32::from(vk)) {
                REBIND_WAIT_RELEASE.store(true, Ordering::Relaxed);
                arm_capture_close_latch(u32::from(vk));
                rt.state.finish_rebind(vk);
                sync_capture_flags(&rt.state);
                return;
            }
        }
        sync_capture_flags(&rt.state);
        return;
    }

    // 1. If an in-menu keyboard text prompt is open, capture ALL printable ASCII symbols,
    //    international layouts (`ToUnicodeEx`), synthetic touch/virtual chars, and `Ctrl+V` paste!
    if rt.state.text_prompt.is_some() {
        sync_capture_flags(&rt.state);
        PREV_CTRL_F.store(key_down(0x11) && key_down(0x46), Ordering::Relaxed);
        let mut prev = PREV_KEYS.lock().unwrap_or_else(|e| e.into_inner());
        let mut synth_chars = Vec::new();
        drain_synthetic_text_chars(&mut synth_chars);

        if !PREV_TEXT_PROMPT_OPEN.swap(true, Ordering::Relaxed) {
            // Seed currently held keys (e.g. Enter that opened the prompt) so they don't
            // instantaneously confirm or inject phantom characters on the opening poll!
            for (vk, slot) in prev.iter_mut().enumerate() {
                *slot = key_down(vk as i32);
            }
            if let Ok(mut rep) = BACKSPACE_REPEAT.lock() {
                *rep = (None, None);
            }
            return;
        }

        // Apply any synthetic/Unicode-keyboard (`scancode == 0`) characters forwarded from `WM_CHAR`.
        for c in synth_chars {
            rt.state.handle_text_input(Some(c), false, false, false);
        }

        let edge = |vk: usize, p: &mut [bool; 256]| -> bool {
            let down = key_down(vk as i32);
            let fired = down && !p[vk];
            p[vk] = down;
            fired
        };

        // Track CapsLock toggles locally too so preview/non-WndProc hosts stay accurate.
        if edge(0x14, &mut prev) {
            let cur = caps_lock_is_on();
            note_caps_lock_state(!cur);
        }

        let shift = key_down(0x10);
        let ctrl_any = key_down(0x11);
        let alt_any = key_down(0x12);
        let alt_right = key_down(0xA5);
        let alt_gr = alt_right || (ctrl_any && alt_any);
        let ctrl_shortcut = ctrl_any && !alt_any;
        let pure_alt = alt_any && !ctrl_any && !alt_right;

        if edge(0x1B, &mut prev) {
            arm_capture_close_latch(0x1B);
            rt.state.handle_text_input(None, false, false, true);
            PREV_TEXT_PROMPT_OPEN.store(false, Ordering::Relaxed);
            if let Ok(mut rep) = BACKSPACE_REPEAT.lock() {
                *rep = (None, None);
            }
            rt.timer.prev_select = key_down(0x0D) || key_down(0x65);
            rt.timer.prev_back = key_down(0x08) || key_down(0x60);
        } else if edge(0x0D, &mut prev) {
            arm_capture_close_latch(0x0D);
            rt.state.handle_text_input(None, false, true, false);
            PREV_TEXT_PROMPT_OPEN.store(false, Ordering::Relaxed);
            if let Ok(mut rep) = BACKSPACE_REPEAT.lock() {
                *rep = (None, None);
            }
            rt.timer.prev_select = key_down(0x0D) || key_down(0x65);
            rt.timer.prev_back = key_down(0x08) || key_down(0x60);
        } else {
            // Backspace with `Ctrl+Backspace` clear-all and smooth hold-repeat (420 ms -> 45 ms).
            let bs_down = key_down(0x08);
            let bs_edge = bs_down && !prev[0x08];
            prev[0x08] = bs_down;
            if bs_edge {
                if ctrl_shortcut {
                    if let Some(p) = rt.state.text_prompt.as_mut()
                        && !p.buffer.is_empty()
                    {
                        p.buffer.clear();
                        rt.state.dirty = true;
                        sound::play(sound::MenuSound::NavLeftRight);
                    }
                } else {
                    rt.state.handle_text_input(None, true, false, false);
                }
                if let Ok(mut rep) = BACKSPACE_REPEAT.lock() {
                    let now = Instant::now();
                    *rep = (Some(now), Some(now));
                }
            } else if bs_down && !ctrl_shortcut {
                if let Ok(mut rep) = BACKSPACE_REPEAT.lock() {
                    let now = Instant::now();
                    if let (Some(started), Some(last)) = *rep
                        && now.duration_since(started) >= Duration::from_millis(420)
                        && now.duration_since(last) >= Duration::from_millis(45)
                    {
                        rep.1 = Some(now);
                        rt.state.handle_text_input(None, true, false, false);
                    }
                }
            } else if let Ok(mut rep) = BACKSPACE_REPEAT.lock()
                && rep.0.is_some()
            {
                *rep = (None, None);
            }

            // `Ctrl+V` clipboard paste (sanitized single-line ASCII, respects 48-char cap).
            let paste_edge = ctrl_shortcut && edge(0x56, &mut prev);
            if paste_edge && let Some(clip) = read_clipboard_unicode_text() {
                let _ = apply_pasted_text_to_state(&mut rt.state, &clip);
            }

            // Query foreground window keyboard layout once per poll for exact multi-layout translation.
            let hkl = resolve_text_input_win32()
                .map(|f| unsafe { (f.get_keyboard_layout)(fg_tid) })
                .unwrap_or(0);
            let caps_lock = caps_lock_is_on();

            // Always update edge state for EVERY printable VK (even while Ctrl/Alt is held so
            // releasing Ctrl before `V` never leaks a trailing `'v'`!).
            for &vk in TEXT_PROMPT_PRINTABLE_VKS {
                if ctrl_shortcut && vk == 0x56 {
                    continue; // Already edge-sampled for `Ctrl+V` above.
                }
                let fired = edge(vk, &mut prev);
                if fired && !ctrl_shortcut && !pure_alt {
                    if let Some(c) = translate_vk_with_hkl(vk, shift, alt_gr, caps_lock, hkl) {
                        rt.state.handle_text_input(Some(c), false, false, false);
                    }
                }
            }
        }
        sync_capture_flags(&rt.state);
        return;
    }
    PREV_TEXT_PROMPT_OPEN.store(false, Ordering::Relaxed);
    if let Ok(mut q) = PENDING_SYNTH_CHARS.try_lock()
        && !q.is_empty()
    {
        q.clear();
    }
    sync_capture_flags(&rt.state);

    // 2. Quick Hotkeys when menu is open (`Shift+F6` -> Waypoint Manager, `Ctrl+F` -> Global Menu Search).
    if trigger_f6 {
        let shift_held = key_down(0x10);
        if shift_held || !rt.state.is_open {
            rt.state.trigger_waypoint_hotkey(shift_held);
        }
    }
    let ctrl_f_down = rt.state.is_open && key_down(0x11) && !key_down(0x12) && key_down(0x46);
    if ctrl_f_down && !PREV_CTRL_F.swap(true, Ordering::Relaxed) {
        rt.state.trigger_global_menu_search();
        sync_capture_flags(&rt.state);
        return;
    } else if !ctrl_f_down {
        PREV_CTRL_F.store(false, Ordering::Relaxed);
    }

    let Runtime { state, timer, .. } = &mut *rt;
    if wnd_open_fallback {
        state.toggle_open(false);
        timer.prev_open = false;
        timer.was_open = false;
        timer.reset_held();
        KEY_TIMER_NEEDS_SYNC.store(true, Ordering::Relaxed);
    } else {
        timer.step(
            effective_poll_open,
            up,
            down,
            left,
            right,
            select,
            back,
            false,
            &KEY_TIMER_NEEDS_SYNC,
            state,
        );
    }

    // Classic Menyoo Mouse Support (`Menu::bit_mouse`) while menu is open.
    if state.is_open && state.cfg.mouse_support {
        let lmb = key_down(0x01);
        let rmb = key_down(0x02);
        let left_click = lmb && !PREV_LMB.swap(lmb, Ordering::Relaxed);
        let right_click = rmb && !PREV_RMB.swap(rmb, Ordering::Relaxed);
        let wheel = PENDING_WHEEL.swap(0, Ordering::Relaxed);

        // Prefer the registered DX12 swapchain HWND when valid so multi-monitor / mixed-DPI
        // child or IME focus windows never skew client cursor coordinate mapping.
        let target_hwnd = {
            let sc_raw = SWAPCHAIN_HWND.load(Ordering::Acquire);
            if sc_raw != 0 {
                let sc_h = HWND(sc_raw as *mut std::ffi::c_void);
                if unsafe { IsWindow(Some(sc_h)).as_bool() } {
                    sc_h
                } else {
                    hwnd
                }
            } else {
                hwnd
            }
        };
        let mut pt = POINT::default();
        let mut rc = RECT::default();
        // SAFETY: querying cursor + client rect of our own foreground / swapchain window.
        let ok = unsafe {
            GetCursorPos(&mut pt).is_ok()
                && ScreenToClient(target_hwnd, &mut pt).as_bool()
                && GetClientRect(target_hwnd, &mut rc).is_ok()
        };
        let cw = rc.right - rc.left;
        let ch = rc.bottom - rc.top;
        if let Some((cx, cy)) = ok
            .then(|| map_client_point_to_canvas(pt.x, pt.y, cw, ch))
            .flatten()
        {
            let prev_cx = PREV_MOUSE_CX.load(Ordering::Relaxed);
            let prev_cy = PREV_MOUSE_CY.load(Ordering::Relaxed);
            if prev_cx == i32::MIN || prev_cy == i32::MIN {
                PREV_MOUSE_CX.store(cx, Ordering::Relaxed);
                PREV_MOUSE_CY.store(cy, Ordering::Relaxed);
            }
            if mouse_hover_should_dispatch(prev_cx, prev_cy, cx, cy, left_click, right_click, wheel) {
                PREV_MOUSE_CX.store(cx, Ordering::Relaxed);
                PREV_MOUSE_CY.store(cy, Ordering::Relaxed);
                state.handle_mouse(cx, cy, left_click, right_click, wheel);
            }
        } else if wheel != 0 || right_click {
            state.handle_mouse(-1, -1, false, right_click, wheel);
        }
    } else {
        PENDING_WHEEL.store(0, Ordering::Relaxed);
        PREV_LMB.store(false, Ordering::Relaxed);
        PREV_RMB.store(false, Ordering::Relaxed);
        PREV_MOUSE_CX.store(i32::MIN, Ordering::Relaxed);
        PREV_MOUSE_CY.store(i32::MIN, Ordering::Relaxed);
    }
    sync_capture_flags(state);
}

// ---------------------------------------------------------------------------
// Public hooks called by `host-input` (`gameinput.rs`, `pc_kbm.rs`) & `run.rs`
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) fn with_state_mut<R>(f: impl FnOnce(&mut MenyooState) -> R) -> R {
    let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
    let out = f(&mut rt.state);
    sync_capture_flags(&rt.state);
    out
}

/// Cleanly shuts down P2P Co-Op, scripts, Rainbomizer hooks, and all loaded native plugins
/// (`menyoo_plugin_shutdown` + `FreeLibrary`).
pub fn shutdown() {
    coop::shutdown();
    scripts::stop_all_scripts();
    hook::uninstall_rainbomizer_hooks();
    plugins::unload_all_plugins();
}

/// Records the mapped title PE base address for Menyoo's Engine Inspector &
/// optionally installs the self-validating 5-byte main-thread cheat dispatcher
/// when `MENYOO_DX12_LIVE_HOOKS=1`.
pub fn set_title_image_base(base: usize) {
    BRIDGE.title_image_base.store(base as u64, Ordering::Relaxed);
    if enabled() && base != 0 {
        let stuff_dir = config::resolve_stuff_dir();
        let rvas = trainer::RvaTable::load(&stuff_dir);
        plugins::sync_rvas(&rvas);
        let auto_hooks = hook::auto_install_env()
            || (PROXY_MODE.load(Ordering::Relaxed)
                && std::env::var("MENYOO_DX12_LIVE_HOOKS").ok().as_deref() != Some("0"));
        let _hook_res = if auto_hooks {
            let res = hook::install(base as u64, &rvas);
            match res {
                Ok(()) => {
                    tracing::info!(
                        base = format_args!("{base:#x}"),
                        callsite = format_args!("{:#x}", rvas.main_tick_callsite),
                        "Menyoo 5-byte main-thread cheat dispatcher installed"
                    );
                    if let Ok(mut rt) = runtime().try_lock() {
                        rt.state.rvas = rvas;
                        rt.state.dirty = true;
                    }
                }
                Err(e) => tracing::warn!(reason = e, "Menyoo main-thread cheat hook not installed"),
            }
            res
        } else {
            Err("MENYOO_DX12_LIVE_HOOKS not enabled")
        };
    }
}

/// Feeds real Gamepad controller button bitmask (from host input) into Menyoo.
/// Exact classic Menyoo combo: `RB (0x800) + D-Pad Left (0x100)` toggles open/close.
/// Returns `true` if Menyoo is currently open and the caller should suppress menu buttons.
pub fn feed_gamepad_buttons(buttons: u32, pad_connected: bool) -> bool {
    HOST_FEEDS_GAMEPAD.store(pad_connected, Ordering::Relaxed);
    feed_gamepad_buttons_inner(buttons, pad_connected)
}

fn pad_capture_nav_suppress_mask(buttons: u32, pad_connected: bool) -> u32 {
    let held_now = if pad_connected {
        buttons & PAD_CAPTURE_BUTTONS_MASK
    } else {
        0
    };
    if full_keyboard_capture_active() {
        PAD_CAPTURE_PREV_ACTIVE.store(true, Ordering::Release);
        PAD_CAPTURE_NAV_HELD.store(held_now, Ordering::Relaxed);
        return PAD_CAPTURE_BUTTONS_MASK;
    }
    if PAD_CAPTURE_PREV_ACTIVE.swap(false, Ordering::AcqRel) {
        arm_pad_capture_close_latch();
        PAD_CAPTURE_NAV_HELD.fetch_or(held_now, Ordering::Relaxed);
        return PAD_CAPTURE_BUTTONS_MASK;
    }
    if PAD_CAPTURE_CLOSE_ACTIVE.load(Ordering::Acquire) {
        let now = monotonic_ms();
        let max_ms = PAD_CAPTURE_CLOSE_MAX_MS.load(Ordering::Relaxed);
        if now >= max_ms {
            clear_pad_capture_close_latch();
            return 0;
        }
        if now < PAD_CAPTURE_CLOSE_MIN_MS.load(Ordering::Relaxed) {
            PAD_CAPTURE_NAV_HELD.store(held_now, Ordering::Relaxed);
            return PAD_CAPTURE_BUTTONS_MASK;
        }
        let prev_held = PAD_CAPTURE_NAV_HELD.load(Ordering::Relaxed);
        let still_held = prev_held & held_now;
        PAD_CAPTURE_NAV_HELD.store(still_held, Ordering::Relaxed);
        if still_held == 0 {
            maybe_clear_pad_capture_close_latch();
        }
        return still_held;
    }
    0
}

fn feed_gamepad_buttons_inner(buttons: u32, pad_connected: bool) -> bool {
    BRIDGE.pad_connected.store(pad_connected, Ordering::Relaxed);
    if !enabled() {
        BRIDGE.pad_buttons.store(buttons, Ordering::Relaxed);
        return false;
    }
    ensure_input_thread();
    const A: u32 = 0x4;
    const B: u32 = 0x8;
    const UP: u32 = 0x40;
    const DOWN: u32 = 0x80;
    const LEFT: u32 = 0x100;
    const RIGHT: u32 = 0x200;
    const RB: u32 = 0x800;

    let nav_suppress = pad_capture_nav_suppress_mask(buttons, pad_connected);
    let effective = buttons & !nav_suppress;
    BRIDGE.pad_buttons.store(effective, Ordering::Relaxed);

    let sync_timer_to_raw = |pt: &mut PressTimer, raw: u32| {
        let r_left = (raw & LEFT) != 0;
        let r_open = (raw & RB != 0) && r_left;
        PAD_PREV_OPEN.store(r_open, Ordering::Relaxed);
        pt.prev_open = r_open;
        pt.prev_up = (raw & UP) != 0;
        pt.prev_down = (raw & DOWN) != 0;
        pt.prev_left = r_left && (raw & RB == 0);
        pt.prev_right = (raw & RIGHT) != 0;
        pt.prev_select = (raw & A) != 0;
        pt.prev_back = (raw & B) != 0;
        pt.held_dir = 0;
        pt.hold_started = None;
        pt.last_repeat = None;
    };

    // During active `text_prompt` / `awaiting_rebind` (and its post-exit grace window), completely
    // suppress controller navigation & toggle chords so nothing leaks behind the modal!
    if nav_suppress == PAD_CAPTURE_BUTTONS_MASK {
        PAD_TOGGLE_CHORD_ACTIVE.store(false, Ordering::Relaxed);
        let mut pt = PAD_TIMER.lock().unwrap_or_else(|e| e.into_inner());
        sync_timer_to_raw(&mut pt, buttons);
        return true;
    }

    let open = (effective & RB != 0) && (effective & LEFT != 0);
    let left_down = (effective & LEFT) != 0;
    if !pad_connected || !left_down {
        PAD_TOGGLE_CHORD_ACTIVE.store(false, Ordering::Relaxed);
    } else if open {
        PAD_TOGGLE_CHORD_ACTIVE.store(true, Ordering::Relaxed);
    }
    let up = effective & UP != 0;
    let down = effective & DOWN != 0;
    let left = left_down && (effective & RB == 0);
    let right = effective & RIGHT != 0;
    let select = effective & A != 0;
    let back = effective & B != 0;

    let was_open_before = BRIDGE.menu_open.load(Ordering::Relaxed);
    if !was_open_before {
        PAD_TIMER_NEEDS_SYNC.store(true, Ordering::Relaxed);
    }
    let was_open_chord = PAD_PREV_OPEN.swap(open, Ordering::Relaxed);
    if open || was_open_chord || was_open_before {
        let mut pt = PAD_TIMER.lock().unwrap_or_else(|e| e.into_inner());
        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
        if rt.state.text_prompt.is_some() || rt.state.pending_rebind.is_some() {
            sync_capture_flags(&rt.state);
            PAD_CAPTURE_NAV_HELD.store(
                if pad_connected { buttons & PAD_CAPTURE_BUTTONS_MASK } else { 0 },
                Ordering::Relaxed,
            );
            BRIDGE
                .pad_buttons
                .store(buttons & !PAD_CAPTURE_BUTTONS_MASK, Ordering::Relaxed);
            PAD_TOGGLE_CHORD_ACTIVE.store(false, Ordering::Relaxed);
            sync_timer_to_raw(&mut pt, buttons);
            return true;
        }
        pt.step(
            open,
            up,
            down,
            left,
            right,
            select,
            back,
            true,
            &PAD_TIMER_NEEDS_SYNC,
            &mut rt.state,
        );
        if was_open_before && !rt.state.is_open {
            arm_menu_close_nav_latch(buttons);
        }
        // Keep `prev_*` latched for any button still held from capture exit so it cannot fire
        // a phantom edge even if held past the safety timeout.
        if nav_suppress != 0 {
            if (nav_suppress & UP) != 0 { pt.prev_up = true; }
            if (nav_suppress & DOWN) != 0 { pt.prev_down = true; }
            if (nav_suppress & LEFT) != 0 { pt.prev_left = true; }
            if (nav_suppress & RIGHT) != 0 { pt.prev_right = true; }
            if (nav_suppress & A) != 0 { pt.prev_select = true; }
            if (nav_suppress & B) != 0 { pt.prev_back = true; }
            if (nav_suppress & (RB | LEFT)) != 0 {
                pt.prev_open = (buttons & RB != 0) && (buttons & LEFT != 0);
                PAD_PREV_OPEN.store(pt.prev_open, Ordering::Relaxed);
            }
        }
        sync_capture_flags(&rt.state);
        if rt.state.text_prompt.is_some() || rt.state.pending_rebind.is_some() {
            PAD_CAPTURE_NAV_HELD.store(
                if pad_connected { buttons & PAD_CAPTURE_BUTTONS_MASK } else { 0 },
                Ordering::Relaxed,
            );
            BRIDGE
                .pad_buttons
                .store(buttons & !PAD_CAPTURE_BUTTONS_MASK, Ordering::Relaxed);
        }
    }
    let menu_now_open = BRIDGE.menu_open.load(Ordering::Relaxed);
    if !menu_now_open && !was_open_before {
        sync_menu_close_nav_latch_release(if pad_connected { buttons } else { 0 });
    }
    menu_now_open
        || full_keyboard_capture_active()
        || nav_suppress != 0
}

/// True while Menyoo is open (used by `gameinput.rs` for `Menu::DisableControls()`).
pub fn is_open() -> bool {
    enabled() && BRIDGE.menu_open.load(Ordering::Relaxed)
}

#[inline]
fn full_keyboard_capture_active() -> bool {
    TEXT_PROMPT_ACTIVE.load(Ordering::Acquire)
        || BRIDGE.text_prompt_active.load(Ordering::Acquire)
        || AWAITING_REBIND_ACTIVE.load(Ordering::Acquire)
        || BRIDGE.awaiting_rebind.load(Ordering::Relaxed)
}

/// Returns whether `menyooStuff/menyoo_proxy.log` diagnostic logging is enabled in config.
pub fn proxy_log_enabled() -> bool {
    BRIDGE.proxy_log_enabled.load(Ordering::Relaxed)
}

/// Lock-free gate for per-frame FPS/frametime sampling in `dxgi.dll`:
/// false whenever Menyoo is closed and both FPS & Telemetry HUD widgets are disabled!
pub fn wants_fps_telemetry() -> bool {
    enabled()
        && (BRIDGE.menu_open.load(Ordering::Relaxed)
            || DISPLAY_FPS_ACTIVE.load(Ordering::Relaxed)
            || DISPLAY_TELEMETRY_ACTIVE.load(Ordering::Relaxed))
}

/// Lock-free gate for `QueryVideoMemoryInfo` / `K32GetProcessMemoryInfo` OS queries in `dxgi.dll`:
/// true ONLY while Menyoo is open OR `display_telemetry` is explicitly enabled!
pub fn wants_memory_telemetry() -> bool {
    enabled()
        && (BRIDGE.menu_open.load(Ordering::Relaxed)
            || DISPLAY_TELEMETRY_ACTIVE.load(Ordering::Relaxed))
}

#[inline]
fn blocks_game_vk_with_ctrl(vk: u32, ctrl_held: bool) -> bool {
    if !enabled() {
        return false;
    }
    if full_keyboard_capture_active() {
        return is_keyboard_vk(vk);
    }
    if capture_close_latch_blocks_vk(vk) {
        return true;
    }
    let open_vk = BRIDGE.open_vk.load(Ordering::Relaxed);
    if open_vk != 0 && vk == open_vk {
        return true;
    }
    if !BRIDGE.menu_open.load(Ordering::Relaxed) {
        return false;
    }
    if config::block_all_game_input_while_open() {
        return is_keyboard_vk(vk) || matches!(vk, 0x01..=0x06);
    }
    // Block `F` ONLY while `Ctrl` is held (`Ctrl+F` Global Menu Search) so plain `F` passes through!
    if vk == 0x46 && ctrl_held {
        return true;
    }
    matches!(vk, 0x25..=0x28)
}

/// Returns whether Win32 virtual key `vk` should be blocked from reaching the host game.
///
/// - While a Menyoo `text_prompt` (e.g. Search / Custom Coords) or keybind rebind is active
///   (plus a brief release latch after closing with `Enter`/`Esc`), blocks the entire keyboard
///   (`0x08..=0xFE`) so typing never moves the player or opens in-game menus.
/// - During normal menu navigation: blocks ONLY the configured open toggle key (`open_vk`,
///   default `F7`), the 4 keyboard Arrow Keys (`VK_LEFT 0x25`, `VK_UP 0x26`, `VK_RIGHT 0x27`,
///   `VK_DOWN 0x28`), and `F` (`0x46`) strictly while `Ctrl` is held (`Ctrl+F` Global Menu Search).
/// - Leaves `WASD`, plain `F`, `Enter`, `Backspace`, `Space`, `Esc`, Numpad, mouse buttons, and
///   all other keys completely untouched for the game during normal menu navigation.
pub fn blocks_game_vk(vk: u32) -> bool {
    let ctrl_f_guard = vk == 0x46
        && BRIDGE.menu_open.load(Ordering::Relaxed)
        && key_down(0x11)
        && !key_down(0x12);
    blocks_game_vk_with_ctrl(vk, ctrl_f_guard)
}

/// Returns whether a Win32 virtual key belongs to Menyoo and should be blocked from the game.
pub fn blocks_key(vk: u32) -> bool {
    blocks_game_vk(vk)
}

/// Returns `true` when modal controller button capture is active (`text_prompt` or
/// `awaiting_rebind`, plus its brief post-exit release latch).
pub fn blocks_game_pad_capture() -> bool {
    if !enabled() {
        return false;
    }
    if full_keyboard_capture_active() {
        return true;
    }
    if !PAD_CAPTURE_CLOSE_ACTIVE.load(Ordering::Acquire) {
        return false;
    }
    let now = monotonic_ms();
    if now >= PAD_CAPTURE_CLOSE_MAX_MS.load(Ordering::Relaxed) {
        clear_pad_capture_close_latch();
        return false;
    }
    if now < PAD_CAPTURE_CLOSE_MIN_MS.load(Ordering::Relaxed) {
        return true;
    }
    if pad_capture_any_held() {
        true
    } else {
        maybe_clear_pad_capture_close_latch();
        false
    }
}

fn arm_menu_close_nav_latch(bridge_buttons: u32) {
    let mut xmask = 0u16;
    let mut sdl_mask = 0u32;
    if (bridge_buttons & 0x0040) != 0 { xmask |= 0x0001; sdl_mask |= 1 << 11; } // UP
    if (bridge_buttons & 0x0080) != 0 { xmask |= 0x0002; sdl_mask |= 1 << 12; } // DOWN
    if (bridge_buttons & 0x0100) != 0 { xmask |= 0x0004; sdl_mask |= 1 << 13; } // LEFT
    if (bridge_buttons & 0x0200) != 0 { xmask |= 0x0008; sdl_mask |= 1 << 14; } // RIGHT
    if (bridge_buttons & 0x0004) != 0 { xmask |= 0x1000; sdl_mask |= 1 << 0; }  // A / Cross
    if (bridge_buttons & 0x0008) != 0 { xmask |= 0x2000; sdl_mask |= 1 << 1; }  // B / Circle
    if xmask != 0 || sdl_mask != 0 {
        for slot in &MENU_NAV_CLOSE_XINPUT_HELD {
            slot.fetch_or(xmask, Ordering::Relaxed);
        }
        MENU_NAV_CLOSE_SDL_HELD.fetch_or(sdl_mask, Ordering::Relaxed);
        MENU_NAV_CLOSE_MAX_MS.store(
            monotonic_ms().saturating_add(CAPTURE_CLOSE_MAX_HOLD_MS),
            Ordering::Release,
        );
    }
    MENU_NAV_PREV_OPEN.store(false, Ordering::Release);
}

#[inline]
fn clear_menu_close_nav_latch() {
    MENU_NAV_CLOSE_MAX_MS.store(0, Ordering::Release);
    MENU_NAV_PREV_OPEN.store(false, Ordering::Release);
    MENU_NAV_CLOSE_SDL_HELD.store(0, Ordering::Relaxed);
    for slot in &MENU_NAV_CLOSE_XINPUT_HELD {
        slot.store(0, Ordering::Relaxed);
    }
}

/// Immediately clears any post-close latched nav bits whose physical buttons have been released.
#[inline]
fn sync_menu_close_nav_latch_release(bridge_buttons: u32) {
    if MENU_NAV_CLOSE_MAX_MS.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mut still_sdl = 0u32;
    let mut still_x = 0u16;
    if (bridge_buttons & 0x0004) != 0 { still_sdl |= 1 << 0; still_x |= 0x1000; }
    if (bridge_buttons & 0x0008) != 0 { still_sdl |= 1 << 1; still_x |= 0x2000; }
    if (bridge_buttons & 0x0040) != 0 { still_sdl |= 1 << 11; still_x |= 0x0001; }
    if (bridge_buttons & 0x0080) != 0 { still_sdl |= 1 << 12; still_x |= 0x0002; }
    if (bridge_buttons & 0x0100) != 0 { still_sdl |= 1 << 13; still_x |= 0x0004; }
    if (bridge_buttons & 0x0200) != 0 { still_sdl |= 1 << 14; still_x |= 0x0008; }
    let rem_sdl = MENU_NAV_CLOSE_SDL_HELD.fetch_and(still_sdl, Ordering::Relaxed) & still_sdl;
    let mut rem_x = 0u16;
    for slot in &MENU_NAV_CLOSE_XINPUT_HELD {
        rem_x |= slot.fetch_and(still_x, Ordering::Relaxed) & still_x;
    }
    if rem_sdl == 0 && rem_x == 0 {
        MENU_NAV_CLOSE_MAX_MS.store(0, Ordering::Release);
    }
}

/// Maps a Win32 virtual-key code (`open_vk`) to its USB HID / SDL3 `SDL_Scancode`.
#[inline]
pub fn vk_to_sdl_scancode(vk: u32) -> u32 {
    match vk {
        0x70..=0x7B => 58 + (vk - 0x70), // F1..=F12 -> 58..=69 (F7 = 64, F8 = 65)
        0x2D => 73,                      // Insert
        0x24 => 74,                      // Home
        0x21 => 75,                      // PageUp
        0x2E => 76,                      // Delete
        0x23 => 77,                      // End
        0x22 => 78,                      // PageDown
        0x6A => 85,                      // Numpad *
        0x6D => 86,                      // Numpad -
        0x6B => 87,                      // Numpad +
        _ => 0,
    }
}

/// Returns the USB HID / SDL scancode corresponding to the configured open toggle key (`open_vk`).
#[inline]
pub fn open_key_sdl_scancode() -> u32 {
    vk_to_sdl_scancode(BRIDGE.open_vk.load(Ordering::Relaxed))
}

#[inline]
fn blocks_game_sdl_scancode_with_ctrl(scancode: u32, ctrl_held: bool) -> bool {
    if !enabled() {
        return false;
    }
    if full_keyboard_capture_active() || capture_close_latch_blocks_char() {
        return (4..=231).contains(&scancode);
    }
    let open_sc = open_key_sdl_scancode();
    if open_sc != 0 && scancode == open_sc {
        return true;
    }
    if !BRIDGE.menu_open.load(Ordering::Relaxed) {
        return false;
    }
    if config::block_all_game_input_while_open() {
        return (4..=231).contains(&scancode);
    }
    // Block `SDL_SCANCODE_F` (`9`) strictly while `Ctrl` is held (`Ctrl+F` Global Menu Search).
    if scancode == 9 && ctrl_held {
        return true;
    }
    matches!(scancode, 40 | 42 | 79..=82 | 88 | 90 | 92..=94 | 96 | 98)
}

/// Returns whether an SDL3/SDL2 `SDL_Scancode` should be suppressed from reaching the host game.
///
/// - During `text_prompt` / `awaiting_rebind`: suppresses all standard keyboard scancodes (`4..=231`).
/// - Always suppresses the configured open toggle key (default `F7` = scancode `64`).
/// - While Menyoo is open: suppresses Arrow keys (`79..=82`), `Return` (`40`), `Backspace` (`42`),
///   Numpad nav keys (`KP_ENTER 88`, `KP_2 90`, `KP_4 92`, `KP_5 93`, `KP_6 94`, `KP_8 96`,
///   `KP_0 98`), and `F` (`9`) strictly while `Ctrl` is held (`Ctrl+F` Global Menu Search),
///   leaving `WASD` (`26, 4, 22, 7`), plain `F`, `Space` (`44`), `Esc` (`41`), etc. untouched!
pub fn blocks_game_sdl_scancode(scancode: u32) -> bool {
    let ctrl_f_guard = scancode == 9
        && BRIDGE.menu_open.load(Ordering::Relaxed)
        && key_down(0x11)
        && !key_down(0x12);
    blocks_game_sdl_scancode_with_ctrl(scancode, ctrl_f_guard)
}

/// Returns whether an SDL3/SDL2 `SDL_GamepadButton` (`0=South/A`, `1=East/B`, `11..=14=D-Pad`)
/// should be suppressed from reaching the host game.
pub fn blocks_game_sdl_gamepad_button(btn: i32) -> bool {
    if !enabled() || !(0..=14).contains(&btn) {
        return false;
    }
    if blocks_game_pad_capture() {
        // Suppress all buttons except L3(7) / R3(8) during modal text_prompt / rebind capture.
        return !matches!(btn, 7 | 8);
    }
    let menu_open = BRIDGE.menu_open.load(Ordering::Relaxed);
    let block_all = config::block_all_game_input_while_open();
    if menu_open {
        // Full-isolation mode blocks ALL gamepad buttons while open; default mode suppresses ONLY
        // D-Pad (11..=14) + A/Cross (0) + B/Circle (1) so X/Y/LB/RB/Start/sticks keep working!
        if block_all || matches!(btn, 0 | 1 | 11..=14) {
            MENU_NAV_PREV_OPEN.store(true, Ordering::Release);
            MENU_NAV_CLOSE_SDL_HELD.fetch_or(1u32 << (btn as u32), Ordering::Relaxed);
            return true;
        }
        return false;
    }
    // Instant toggle-chord guard on DPAD_LEFT(13) whenever RB/R1(10) is held!
    if btn == 13
        && (PAD_TOGGLE_CHORD_ACTIVE.load(Ordering::Relaxed)
            || (HOST_SDL_RAW_MASK.load(Ordering::Relaxed) & (1u32 << 10)) != 0)
    {
        return true;
    }
    // If menu just closed via keyboard/F7 while an SDL nav button was held, arm the release latch.
    if MENU_NAV_PREV_OPEN.swap(false, Ordering::AcqRel) {
        let latch_bits = if block_all {
            0x7FFF
        } else {
            (1 << 0) | (1 << 1) | (0xF << 11)
        };
        let held_nav = HOST_SDL_RAW_MASK.load(Ordering::Relaxed) & latch_bits;
        if held_nav != 0 {
            MENU_NAV_CLOSE_SDL_HELD.fetch_or(held_nav, Ordering::Relaxed);
            MENU_NAV_CLOSE_MAX_MS.store(
                monotonic_ms().saturating_add(CAPTURE_CLOSE_MAX_HOLD_MS),
                Ordering::Release,
            );
        }
    }
    // Post-close release latch: keep B/A/D-Pad suppressed until physically released (capped 500 ms).
    let max_ms = MENU_NAV_CLOSE_MAX_MS.load(Ordering::Acquire);
    if max_ms != 0 {
        if monotonic_ms() >= max_ms {
            clear_menu_close_nav_latch();
        } else {
            let bit = 1u32 << (btn as u32);
            if (MENU_NAV_CLOSE_SDL_HELD.load(Ordering::Relaxed) & bit) != 0 {
                return true;
            }
        }
    }
    false
}

/// Returns the exact `XINPUT_GAMEPAD_*` `wButtons` bitmask that should be cleared from the
/// host game's `XInputGetState` result for controller `user_index` (`0..4`).
///
/// - While a Menyoo `text_prompt` or keybind rebind is active (or during its 50 ms post-exit
///   grace window): returns [`XINPUT_CAPTURE_BUTTONS_MASK`] (`0xF33F`: D-Pad + Start/Back +
///   LB/RB + A/B/X/Y), leaving thumbstick clicks (`L3`/`R3`), sticks, and triggers untouched.
/// - While Menyoo is open: returns [`XINPUT_MENU_NAV_MASK`] (`0x300F`: D-Pad + `A` + `B`),
///   leaving sticks, triggers, `X`, `Y`, `LB`, `RB`, `Start`, `Back`, `L3`, `R3` untouched!
/// - After closing the menu (e.g. pressing `B`/`Circle`): latches any still-held `A`/`B`/`D-Pad`
///   bits until physically released (max 500 ms) so closing never leaks an in-game punch/phone tap.
/// - While closed during an active `RB + D-Pad Left` toggle chord: returns [`XINPUT_MENU_DPAD_MASK`].
/// - When closed with no active capture, close latch, or toggle chord: returns `0`.
pub fn xinput_suppressed_buttons_mask_for(user_index: u32, raw_buttons: u16) -> u16 {
    if !enabled() {
        return 0;
    }
    let slot = if (user_index as usize) < PAD_CAPTURE_XINPUT_HELD.len() {
        user_index as usize
    } else {
        0
    };
    let held_now = raw_buttons & XINPUT_CAPTURE_BUTTONS_MASK;
    if full_keyboard_capture_active() {
        PAD_CAPTURE_PREV_ACTIVE.store(true, Ordering::Release);
        PAD_CAPTURE_XINPUT_HELD[slot].store(held_now, Ordering::Relaxed);
        return XINPUT_CAPTURE_BUTTONS_MASK;
    }
    if PAD_CAPTURE_PREV_ACTIVE.swap(false, Ordering::AcqRel) {
        arm_pad_capture_close_latch();
        PAD_CAPTURE_XINPUT_HELD[slot].fetch_or(held_now, Ordering::Relaxed);
        return XINPUT_CAPTURE_BUTTONS_MASK;
    }
    if PAD_CAPTURE_CLOSE_ACTIVE.load(Ordering::Acquire) {
        let now = monotonic_ms();
        let max_ms = PAD_CAPTURE_CLOSE_MAX_MS.load(Ordering::Relaxed);
        if now >= max_ms {
            clear_pad_capture_close_latch();
        } else if now < PAD_CAPTURE_CLOSE_MIN_MS.load(Ordering::Relaxed) {
            PAD_CAPTURE_XINPUT_HELD[slot].store(held_now, Ordering::Relaxed);
            return XINPUT_CAPTURE_BUTTONS_MASK;
        } else {
            let prev_held = PAD_CAPTURE_XINPUT_HELD[slot].load(Ordering::Relaxed);
            let still_held = prev_held & held_now;
            PAD_CAPTURE_XINPUT_HELD[slot].store(still_held, Ordering::Relaxed);
            if still_held != 0 {
                let normal = if BRIDGE.menu_open.load(Ordering::Relaxed) {
                    XINPUT_MENU_NAV_MASK
                } else if PAD_TOGGLE_CHORD_ACTIVE.load(Ordering::Relaxed) {
                    XINPUT_MENU_DPAD_MASK
                } else {
                    0
                };
                return still_held | normal;
            }
            maybe_clear_pad_capture_close_latch();
        }
    }
    let block_all = config::block_all_game_input_while_open();
    if BRIDGE.menu_open.load(Ordering::Relaxed) {
        let mask = if block_all { 0xFFFF } else { XINPUT_MENU_NAV_MASK };
        MENU_NAV_PREV_OPEN.store(true, Ordering::Release);
        MENU_NAV_CLOSE_XINPUT_HELD[slot].store(raw_buttons & mask, Ordering::Relaxed);
        return mask;
    }
    let latch_mask = if block_all { 0xFFFF } else { XINPUT_MENU_NAV_MASK };
    let nav_held_now = raw_buttons & latch_mask;
    if MENU_NAV_PREV_OPEN.swap(false, Ordering::AcqRel) {
        MENU_NAV_CLOSE_XINPUT_HELD[slot].fetch_or(nav_held_now, Ordering::Relaxed);
        MENU_NAV_CLOSE_MAX_MS.store(
            monotonic_ms().saturating_add(CAPTURE_CLOSE_MAX_HOLD_MS),
            Ordering::Release,
        );
    }
    let close_max = MENU_NAV_CLOSE_MAX_MS.load(Ordering::Acquire);
    let mut latched = 0u16;
    if close_max != 0 {
        if monotonic_ms() >= close_max {
            clear_menu_close_nav_latch();
        } else {
            let prev = MENU_NAV_CLOSE_XINPUT_HELD[slot].load(Ordering::Relaxed);
            let still = prev & nav_held_now;
            MENU_NAV_CLOSE_XINPUT_HELD[slot].store(still, Ordering::Relaxed);
            latched = still;
        }
    }
    if PAD_TOGGLE_CHORD_ACTIVE.load(Ordering::Relaxed) {
        latched | XINPUT_MENU_DPAD_MASK
    } else {
        latched
    }
}

/// Convenience wrapper around [`xinput_suppressed_buttons_mask_for`] for controller slot `0`.
pub fn xinput_suppressed_buttons_mask(raw_buttons: u16) -> u16 {
    xinput_suppressed_buttons_mask_for(0, raw_buttons)
}

/// Returns `true` when Controller D-Pad bits (`0x000F`: Up/Down/Left/Right) should be masked
/// from the host game's `XInputGetState`: while Menyoo is open, while the `RB + D-Pad Left`
/// toggle chord is active (until `D-Pad Left` releases), or during modal input capture.
pub fn blocks_game_dpad() -> bool {
    if !enabled() {
        return false;
    }
    if BRIDGE.menu_open.load(Ordering::Relaxed)
        || PAD_TOGGLE_CHORD_ACTIVE.load(Ordering::Relaxed)
        || blocks_game_pad_capture()
    {
        return true;
    }
    // Keep D-Pad suppressed across menu-close on Joystick-Hat / HID hosts until physically released!
    let close_max = MENU_NAV_CLOSE_MAX_MS.load(Ordering::Acquire);
    if close_max != 0 {
        if monotonic_ms() >= close_max {
            clear_menu_close_nav_latch();
        } else if (MENU_NAV_CLOSE_SDL_HELD.load(Ordering::Relaxed) & (0xF << 11)) != 0 {
            return true;
        }
    }
    false
}

/// Returns `true` when `WM_CHAR` / `WM_SYSCHAR` should be swallowed from the host game:
/// while a Menyoo `text_prompt` / keybind rebind is active (plus its brief close latch),
/// OR while Menyoo is open with `Block ALL Game Input While Menu Open` enabled.
pub fn blocks_game_char() -> bool {
    if !enabled() {
        return false;
    }
    full_keyboard_capture_active()
        || capture_close_latch_blocks_char()
        || blocks_game_all_analog_and_mouse()
}

/// Live PC KB+M overrides set from Menyoo -> Player Options -> Controls & Camera.
pub fn live_kbm_overrides() -> Option<(f32, f32, bool)> {
    if !enabled() || !BRIDGE.kbm_override.load(Ordering::Acquire) {
        return None;
    }
    Some((
        f32::from_bits(BRIDGE.mouse_sens_bits.load(Ordering::Relaxed)),
        f32::from_bits(BRIDGE.mouse_deadzone_bits.load(Ordering::Relaxed)),
        BRIDGE.mouse_invert_y.load(Ordering::Relaxed),
    ))
}

pub fn take_mouse_look_toggle_request() -> bool {
    enabled() && BRIDGE.toggle_mouse_look_req.swap(false, Ordering::AcqRel)
}

pub fn live_input_assists() -> (bool, bool, bool, u32) {
    if !enabled() {
        return (false, false, false, 12);
    }
    (
        BRIDGE.auto_sprint.load(Ordering::Relaxed),
        BRIDGE.auto_drive.load(Ordering::Relaxed),
        BRIDGE.rapid_fire.load(Ordering::Relaxed),
        BRIDGE.rapid_fire_hz.load(Ordering::Relaxed),
    )
}

pub fn rumble_disabled() -> bool {
    enabled() && BRIDGE.disable_rumble.load(Ordering::Relaxed)
}

pub fn take_test_rumble_tick() -> bool {
    if !enabled() {
        return false;
    }
    let cur = BRIDGE.test_rumble_ticks.load(Ordering::Relaxed);
    if cur > 0 {
        BRIDGE.test_rumble_ticks.store(cur - 1, Ordering::Relaxed);
        true
    } else {
        false
    }
}

/// Live ambient GI lighting overrides read directly by `ambient.rs` every frame!
/// Returns `(level, [r, g, b], ssao_strength, ssao_radius, hemi)`.
pub fn live_ambient_override() -> Option<(f32, [f32; 3], f32, f32, bool)> {
    if !enabled() || !BRIDGE.ambient_override.load(Ordering::Acquire) {
        return None;
    }
    let level = if BRIDGE.emp_blackout.load(Ordering::Relaxed) {
        0.0
    } else {
        f32::from_bits(BRIDGE.ambient_level_bits.load(Ordering::Relaxed))
    };
    let tint = [
        f32::from_bits(BRIDGE.ambient_r_bits.load(Ordering::Relaxed)),
        f32::from_bits(BRIDGE.ambient_g_bits.load(Ordering::Relaxed)),
        f32::from_bits(BRIDGE.ambient_b_bits.load(Ordering::Relaxed)),
    ];
    let strength = f32::from_bits(BRIDGE.ssao_strength_bits.load(Ordering::Relaxed));
    let radius = f32::from_bits(BRIDGE.ssao_radius_bits.load(Ordering::Relaxed));
    let hemi = BRIDGE.ambient_hemi.load(Ordering::Relaxed);
    Some((level, tint, strength, radius, hemi))
}

pub fn perfmon_override_mode() -> u32 {
    if !enabled() {
        return 0;
    }
    BRIDGE.perfmon_mode.load(Ordering::Relaxed)
}

pub fn take_capture_request() -> bool {
    enabled() && BRIDGE.capture_requested.swap(false, Ordering::AcqRel)
}

pub fn fps_cap() -> u32 {
    if !enabled() {
        return 0;
    }
    BRIDGE.fps_cap.load(Ordering::Relaxed)
}

/// True once the user has enabled Game Speed or Bullet Time (zero-overhead check on QPC!).
pub fn timescale_engaged() -> bool {
    enabled() && BRIDGE.timescale_engaged.load(Ordering::Relaxed)
}

/// Live monotonic `QueryPerformanceCounter` multiplier (`0.15..=3.00`, or Bullet Time on aim).
pub fn live_timescale() -> f32 {
    if !enabled() {
        return 1.0;
    }
    if BRIDGE.bullet_time_on_aim.load(Ordering::Relaxed) && BRIDGE.aim_held.load(Ordering::Relaxed) {
        return f32::from_bits(BRIDGE.bullet_time_scale_bits.load(Ordering::Relaxed)).clamp(0.15, 0.75);
    }
    f32::from_bits(BRIDGE.timescale_bits.load(Ordering::Relaxed)).clamp(0.15, 3.0)
}

/// Updated from `host-input/src/modules/gameinput.rs` for live Bullet Time on Aim.
pub fn set_aim_held(held: bool) {
    BRIDGE.aim_held.store(held, Ordering::Relaxed);
}

/// Lock-free Vision Hax / Color Grading parameters for `over::record_postfx`.
/// Returns `None` when stock with ZERO syscalls (never calls `Instant::now()` / QPC while stock!).
#[inline]
pub fn live_postfx_params() -> Option<PostFxParams> {
    if !enabled() {
        return None;
    }
    let mode = BRIDGE.vision_preset.load(Ordering::Relaxed) as u32;
    let exposure_bits = BRIDGE.postfx_exposure_bits.load(Ordering::Relaxed);
    let contrast_bits = BRIDGE.postfx_contrast_bits.load(Ordering::Relaxed);
    let saturation_bits = BRIDGE.postfx_saturation_bits.load(Ordering::Relaxed);
    // Ultra-fast integer short-circuit: skips `Instant::now()` / QPC & float math on 100% of stock frames!
    if mode == 0
        && exposure_bits == 0
        && contrast_bits == 1.0f32.to_bits()
        && saturation_bits == 1.0f32.to_bits()
    {
        return None;
    }
    let mut params = PostFxParams {
        mode,
        strength: f32::from_bits(BRIDGE.vision_strength_bits.load(Ordering::Relaxed)),
        exposure: f32::from_bits(exposure_bits),
        contrast: f32::from_bits(contrast_bits),
        saturation: f32::from_bits(saturation_bits),
        time_sec: 0.0,
        _pad0: 0.0,
        _pad1: 0.0,
    };
    if !params.is_active() {
        return None;
    }
    params.time_sec = START_INSTANT
        .get_or_init(Instant::now)
        .elapsed()
        .as_secs_f32();
    Some(params)
}

/// Advances Menyoo's presented-frame counter once per swapchain Present (even when closed).
#[inline]
pub fn note_present_frame() {
    if enabled() {
        ensure_input_thread();
        if !HOST_NOTES_PRESENT.load(Ordering::Relaxed) {
            HOST_NOTES_PRESENT.store(true, Ordering::Relaxed);
        }
        BRIDGE.frame_count.fetch_add(1, Ordering::Relaxed);
    }
}

/// Records the active Vision Hax full-screen Post-FX shader pass directly onto the swapchain
/// backbuffer (if a filter is enabled). Expects `back` in `D3D12_RESOURCE_STATE_RENDER_TARGET`
/// and returns it in `D3D12_RESOURCE_STATE_RENDER_TARGET`.
pub fn record_present_postfx(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    format: DXGI_FORMAT,
) -> bool {
    if !enabled() {
        return false;
    }
    let Some(params) = live_postfx_params() else {
        return false;
    };
    d3d12_quad::record_postfx_on_backbuffer(device, list, back, format, params)
}

/// Tracks whether the previous composited frame drew custom SDK v2 plugin 2D HUD commands
/// or IPv6 P2P Co-Op 3D peer nametags, so turning them off triggers one clean transparent clear frame.
static PREV_PLUGIN_DRAWS: AtomicBool = AtomicBool::new(false);

/// True if Menyoo has anything to composite on top of this frame.
/// Uses lock-free `AtomicBool` checks so closed-state overhead is ~0.5 ns (`0.00 ms` GPU!).
pub fn has_overlay_to_draw() -> bool {
    if !enabled() {
        return false;
    }
    ensure_input_thread();
    BRIDGE.overlay_active.load(Ordering::Acquire)
        || plugins::has_plugin_draw_cmds()
        || coop::should_draw_nametags()
        || PREV_PLUGIN_DRAWS.load(Ordering::Relaxed)
        || scripts::has_running_scripts()
        || gpu::composited_png_pending()
}

/// Called inside the host's swapchain Present path while `back` is in
/// `D3D12_RESOURCE_STATE_RENDER_TARGET`.
pub fn record_present_overlay(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    format: DXGI_FORMAT,
    size: (u32, u32),
) -> bool {
    if !enabled() {
        return false;
    }
    ensure_input_thread();
    if !HOST_NOTES_PRESENT.load(Ordering::Relaxed) {
        BRIDGE.frame_count.fetch_add(1, Ordering::Relaxed);
    }

    let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    rt.state.tick_animations(now);
    sync_capture_flags(&rt.state);
    let has_ext_draws = plugins::has_plugin_draw_cmds() || coop::should_draw_nametags();
    let had_ext_draws = PREV_PLUGIN_DRAWS.load(Ordering::Relaxed);
    let need_ext_clear = had_ext_draws && !has_ext_draws;
    if !rt.state.has_visible_hud() && !has_ext_draws && !need_ext_clear {
        drop(rt);
        if gpu::composited_png_pending() {
            gpu::step_composited_snapshot_only(device, list, back);
            return true;
        }
        return false;
    }
    // Re-rasterize on dirty flag, live SDK v2 plugin 2D draws, or P2P Co-Op 3D nametags
    // (throttled to ~30 Hz), or immediately if the GPU surface was just created / recreated
    // or external HUD elements just turned off and need a transparent clear frame.
    // Check the 30 Hz cadence BEFORE calling `coop::nametags_need_redraw()` so a `< 32 ms`
    // throttled frame never destructively consumes `COOP_NAMETAGS_DIRTY`!
    let need_gpu_upload = gpu::surface_needs_upload(device);
    let should_render = need_gpu_upload
        || need_ext_clear
        || (now.duration_since(rt.last_render) >= Duration::from_millis(32)
            && (rt.state.dirty
                || plugins::has_plugin_draw_cmds()
                || coop::nametags_need_redraw()));
    if should_render {
        rt.state.dirty = false;
        rt.last_render = now;
        PREV_PLUGIN_DRAWS.store(has_ext_draws, Ordering::Relaxed);
        let Runtime { state, renderer, .. } = &mut *rt;
        renderer.render(state);
    }
    let dirty_pixels = should_render.then_some(rt.renderer.canvas.pixels.as_slice());
    let dirty_rect = if need_gpu_upload {
        None
    } else {
        rt.renderer.last_upload_rect()
    };
    gpu::record_overlay_rect(device, list, back, format, size, dirty_pixels, dirty_rect)
}

/// Cached optional real DirectX 12 3D gameplay backdrop PNG (`frame-3655.png` / `backdrop.png`)
/// so `menyoo-preview` showcases Menyoo + real Vision Hax shaders offline!
fn cached_preview_backdrop(stuff_dir: &std::path::Path) -> Option<&'static [u32]> {
    static BACKDROP: OnceLock<Option<Vec<u32>>> = OnceLock::new();
    BACKDROP
        .get_or_init(|| {
            let p = postfx::find_default_backdrop(stuff_dir)?;
            postfx::load_png_backdrop(&p, CANVAS_W, CANVAS_H)
        })
        .as_deref()
}

/// Renders one composited preview frame over a real DirectX 12 backdrop (if found on disk)
/// with live Vision Hax CPU Post-FX shaders applied, or a neon sunset gradient fallback.
/// Launches the standalone interactive Win32 preview window.
pub fn run_preview_window() {
    gpu::run_interactive_preview();
}

/// Preview tool (`EZS_SHOT=<dir> menyoo-preview`): one composited frame of the EzsMenu window
/// on browser tab `tab`.
pub fn ezs_preview_frame(tab: usize) -> Option<Vec<u32>> {
    force_enable_for_preview();
    {
        let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
        rt.state.ezs_set_tab(tab);
    }
    render_preview_frame()
}

pub(crate) fn render_preview_frame() -> Option<Vec<u32>> {
    poll_keyboard_now();
    let mut rt = runtime().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    rt.state.tick_animations(now);
    let postfx = rt.state.current_postfx();
    let stuff_dir = rt.state.stuff_dir.clone();
    let Runtime { state, renderer, .. } = &mut *rt;
    renderer.render(state);

    let mut out = if let Some(bg) = cached_preview_backdrop(&stuff_dir) {
        bg.to_vec()
    } else {
        let mut grad = vec![0u32; CANVAS_W * CANVAS_H];
        for y in 0..CANVAS_H {
            let vf = y as f32 / CANVAS_H as f32;
            let bg_r = (24.0 + 108.0 * (1.0 - (vf - 0.56).abs() * 1.9).max(0.0)) as u32;
            let bg_g = (18.0 + 44.0 * (1.0 - vf)) as u32;
            let bg_b = (52.0 + 76.0 * (1.0 - vf * 0.65)) as u32;
            let px = 0xFF00_0000 | (bg_r << 16) | (bg_g << 8) | bg_b;
            grad[y * CANVAS_W..(y + 1) * CANVAS_W].fill(px);
        }
        grad
    };

    if postfx.is_active() {
        postfx::apply_cpu_postfx(&mut out, CANVAS_W, CANVAS_H, postfx);
    }

    for i in 0..(CANVAS_W * CANVAS_H) {
        let bg_px = out[i];
        let bg_r = (bg_px >> 16) & 0xFF;
        let bg_g = (bg_px >> 8) & 0xFF;
        let bg_b = bg_px & 0xFF;

        let p = renderer.canvas.pixels[i];
        let sa = (p >> 24) & 0xFF;
        if sa == 0 {
            continue;
        }
        let sr = (p >> 16) & 0xFF;
        let sg = (p >> 8) & 0xFF;
        let sb = p & 0xFF;
        let inv = 255 - sa;
        let r = (sr + (bg_r * inv + 127) / 255).min(255);
        let g = (sg + (bg_g * inv + 127) / 255).min(255);
        let b = (sb + (bg_b * inv + 127) / 255).min(255);
        out[i] = 0xFF00_0000 | (r << 16) | (g << 8) | b;
    }
    Some(out)
}

/// Serializes unit tests across modules that mutate global `BRIDGE` / input-capture atomics.
#[cfg(test)]
pub(crate) static TEST_INPUT_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_menyoo_main_postfx_banners_and_mouse_cleanly() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = MenyooState::new();
        state.open_menu();
        let mut renderer = MenyooRenderer::new();
        renderer.render(&state);
        let non_zero = renderer.canvas.pixels.iter().filter(|&&p| p != 0).count();
        assert!(non_zero > 50_000, "expected substantial Menyoo UI coverage, got {non_zero}");

        // Verify mouse hit-testing moves selection onto row 4 (Weapon Options) cleanly.
        let menu_x = ((0.06 + state.cfg.menu_pos_x) * CANVAS_W as f32).round() as i32;
        let list_y = ((0.159 + state.cfg.menu_pos_y) * CANVAS_H as f32).round() as i32;
        state.handle_mouse(menu_x + 120, list_y + 4 * 38 + 15, false, false, 0);
        assert_eq!(state.current_op, 4);

        // Verify PostFxParams bypass when stock and active when thermal/graded.
        assert!(!PostFxParams::default().is_active());
        let thermal = PostFxParams {
            mode: 2,
            strength: 0.90,
            ..PostFxParams::default()
        };
        assert!(thermal.is_active());

        // Verify exact native engine 9 32m sector-packed world XYZ pack/unpack round-trip!
        for sample in [
            [1420.4f32, -1840.2, 12.5],
            [-3150.75, 3920.25, 310.0],
            [0.0, 0.0, 0.0],
            [-15.25, -31.9, -4.5],
        ] {
            let packed = trainer::pack_sector_pos(sample);
            let unpacked = trainer::unpack_sector_pos(packed);
            assert!((unpacked[0] - sample[0]).abs() < 1e-3, "X mismatch: {unpacked:?} vs {sample:?}");
            assert!((unpacked[1] - sample[1]).abs() < 1e-3, "Y mismatch: {unpacked:?} vs {sample:?}");
            assert!((unpacked[2] - sample[2]).abs() < 1e-3, "Z mismatch: {unpacked:?} vs {sample:?}");
        }

        // Verify cleanroom RVA JSON loader (Schema v4) against an ephemeral temp file.
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("rvas.json"),
            r#"{ "schema_version": 4,
                 "globals": { "local_player_ped": "0x1234", "weather_struct": "0x5678",
                              "model_info_buckets": "0x9000", "ped_density_mult_1": "0xA000" },
                 "functions": { "set_entity_damage_proof": "0xB000", "commit_veh_color": "0xC000" },
                 "builtin_cheat_vehicles": [{ "name": "TestCar", "hash64": "0xAABBCCDD11223344" }] }"#,
        )
        .expect("write rvas");
        let tbl = trainer::RvaTable::load(tmp.path());
        assert!(tbl.loaded);
        assert_eq!(tbl.local_player_ped, 0x1234);
        assert_eq!(tbl.weather_struct, 0x5678);
        assert_eq!(tbl.model_info_buckets, 0x9000);
        assert_eq!(tbl.ped_density_mult_1, 0xA000);
        assert_eq!(tbl.fn_set_entity_damage_proof, 0xB000);
        assert_eq!(tbl.fn_commit_veh_color, 0xC000);
        assert_eq!(tbl.builtin_vehicles.len(), 1);
        assert_eq!(tbl.builtin_vehicles[0].hash64, 0xAABB_CCDD_1122_3344);

        // Verify Rainbow HSV -> normalized RGB conversion for live vehicle paint.
        let red = trainer::hsv_to_rgb_f32(0.0, 1.0, 1.0);
        let green = trainer::hsv_to_rgb_f32(120.0, 1.0, 1.0);
        let cyan = trainer::hsv_to_rgb_f32(180.0, 1.0, 1.0);
        assert!((red[0] - 1.0).abs() < 1e-4 && red[1].abs() < 1e-4 && red[2].abs() < 1e-4);
        assert!(green[0].abs() < 1e-4 && (green[1] - 1.0).abs() < 1e-4 && green[2].abs() < 1e-4);
        assert!(cyan[0].abs() < 1e-4 && (cyan[1] - 1.0).abs() < 1e-4 && (cyan[2] - 1.0).abs() < 1e-4);

        // Verify Favourites.ini round-trip persistence.
        let favs = vec![menu::SavedCoord {
            name: "Harbor Pier".into(),
            coords: [12.5, -34.0, 9.25],
        }];
        trainer::save_favourites(tmp.path(), &favs).expect("save favs");
        let loaded = trainer::load_favourites(tmp.path());
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "Harbor Pier");

        // Verify custom theme save/list/load & text prompt coordinate parsing.
        trainer::save_custom_theme(tmp.path(), "Neon Gold", &state.cfg).expect("save custom theme");
        let listed = trainer::list_custom_themes(tmp.path());
        assert_eq!(listed, vec!["Neon Gold".to_owned()]);
        let mut cfg_copy = config::MenyooConfig::default();
        assert!(trainer::load_custom_theme(tmp.path(), "Neon Gold", &mut cfg_copy));

        state.open_text_prompt(menu::TextPromptKind::CustomCoords);
        if let Some(p) = state.text_prompt.as_mut() {
            p.buffer = "420.5, -910.0, 33.2".into();
        }
        state.handle_text_input(None, false, true, false);
        assert!((state.custom_coords[0] - 420.5).abs() < 0.01);
        assert!((state.custom_coords[1] + 910.0).abs() < 0.01);

        // Verify Schema v5 RVA JSON loader, ExplosionArgs 16-byte layout, and all 10 live features!
        std::fs::write(
            tmp.path().join("rvas.json"),
            r#"{ "schema_version": 5,
                 "globals": {
                   "object_pool": "0x1111", "waypoint_active": "0x2222", "waypoint_pos": "0x2230",
                   "gps_waypoint_active": "0x3333", "gps_waypoint_pos": "0x3340",
                   "item_info_table": "0x4444", "weapon_info_table": "0x5555", "item_info_base": "0x6666"
                 },
                 "offsets": { "ped_damage_mult_off": "0xcb8", "ped_config_flags_override": "0x9c" },
                 "functions": {
                   "set_entity_alpha": "0x7000", "reset_entity_alpha": "0x7010",
                   "get_ped_config_flags_comp": "0x7020", "get_ped_damage_comp": "0x7030",
                   "get_net_player": "0x7040", "set_police_ignore_player": "0x7050",
                   "set_everyone_ignore_player": "0x7060", "create_object": "0x7070",
                   "object_params_init": "0x7072", "create_object_direct": "0x7074",
                   "destroy_entity": "0x7080", "request_model_by_id": "0x7090",
                   "has_model_loaded": "0x70a0", "add_explosion": "0x70b0",
                   "expl_substruct_ctor": "0x70c0", "give_weapon_to_ped": "0x70d0",
                   "give_weapon_inner": "0x70d4",
                   "equip_ped_weapon": "0x70e0", "set_weapon_infinite_ammo": "0x70f0",
                   "set_weapon_ammo_in_clip": "0x7100", "refill_weapon_clip": "0x7110"
                 } }"#,
        )
        .expect("write v5 rvas");
        let v5 = trainer::RvaTable::load(tmp.path());
        assert!(v5.loaded);
        assert_eq!(v5.object_pool, 0x1111);
        assert_eq!(v5.waypoint_active, 0x2222);
        assert_eq!(v5.weapon_info_table, 0x5555);
        assert_eq!(v5.fn_give_weapon_to_ped, 0x70d0);
        assert_eq!(v5.fn_give_weapon_inner, 0x70d4);
        assert_eq!(v5.fn_object_params_init, 0x7072);
        assert_eq!(v5.fn_create_object_direct, 0x7074);
        assert_eq!(v5.fn_set_weapon_infinite_ammo, 0x70f0);
        assert_eq!(v5.fn_add_explosion, 0x70b0);
        assert_eq!(v5.fn_create_object, 0x7070);
        assert_eq!(v5.fn_get_ped_damage_comp, 0x7030);
        assert_eq!(v5.ped_damage_mult_off, 0xcb8);
        assert!(v5.populated_count() >= 27);

        // Verify 16-byte-aligned CExplosionArgs & CObjectCreationParams invariants
        assert_eq!(size_of::<trainer::ExplosionArgs>(), 0x160);
        assert_eq!(align_of::<trainer::ExplosionArgs>(), 16);
        assert_eq!(size_of::<trainer::ObjectCreationParams>(), 0x100);
        assert_eq!(align_of::<trainer::ObjectCreationParams>(), 16);
        assert_eq!(align_of::<trainer::Vec4A>(), 16);
        let expl = trainer::build_explosion_args(4, [10.0, -20.0, 5.5], 0, &v5);
        assert_eq!(i32::from_le_bytes(expl.raw[0..4].try_into().unwrap()), 4);
        assert!((f32::from_le_bytes(expl.raw[0x10..0x14].try_into().unwrap()) - 10.0).abs() < 1e-4);
        assert!((f32::from_le_bytes(expl.raw[0x18..0x1c].try_into().unwrap()) - 5.5).abs() < 1e-4);
        assert_eq!(u64::from_le_bytes(expl.raw[0x50..0x58].try_into().unwrap()), 0x1_0000_0000);
        assert_eq!(u32::from_le_bytes(expl.raw[0xa8..0xac].try_into().unwrap()), 0xFFFC_FFFF);
        assert_eq!(u32::from_le_bytes(expl.raw[0xc4..0xc8].try_into().unwrap()), 8);
        assert_eq!(expl.raw[0x128], 0xFF);
        assert_eq!(u32::from_le_bytes(expl.raw[0x13c..0x140].try_into().unwrap()), 0xFFFF_FFFF);

        // Verify all 10 newly wired features are marked LIVE (`is_live == true`) in the menu tree!
        let check_live = |s: &mut MenyooState, sub: menu::SubmenuId, label: &str| {
            s.current_sub = sub;
            let items = s.build_items();
            let found = items.iter().find(|it| it.label == label);
            assert!(
                found.is_some_and(|it| it.is_live),
                "expected '{label}' in {sub:?} to be LIVE (is_live == true)"
            );
        };
        check_live(&mut state, menu::SubmenuId::MainMenu, "Object Spooner");
        check_live(&mut state, menu::SubmenuId::PlayerOptions, "Invisibility");
        check_live(&mut state, menu::SubmenuId::PlayerOptions, "Seatbelt & Motorbike Grip (No Fall-Off)");
        check_live(&mut state, menu::SubmenuId::PlayerOptions, "Ignored By Everyone");
        check_live(&mut state, menu::SubmenuId::VehicleOptions, "Seatbelt & Motorbike Grip (No Fall-Off)");
        check_live(&mut state, menu::SubmenuId::MainMenu, "Teleport & Waypoints");
        check_live(&mut state, menu::SubmenuId::TeleportOptions, "Teleport To Waypoint [F6]");
        check_live(&mut state, menu::SubmenuId::TeleportOptions, "Auto-Teleport To Waypoint");
        check_live(&mut state, menu::SubmenuId::TeleportOptions, "Waypoint Manager [Shift+F6]");
        check_live(&mut state, menu::SubmenuId::WaypointManager, "Teleport To Waypoint [F6]");
        check_live(&mut state, menu::SubmenuId::WaypointManager, "Drop Waypoint By X, Y...");
        check_live(&mut state, menu::SubmenuId::WaypointManager, "Clear Active Waypoint");
        // Verify Shift+F6 opens Waypoint Manager directly with clean Back-stack to Teleport & Waypoints
        state.is_open = false;
        state.trigger_waypoint_hotkey(true);
        assert!(state.is_open);
        assert_eq!(state.current_sub, menu::SubmenuId::WaypointManager);
        state.auto_tp_waypoint = true;
        state.sync_hook_loops();
        assert_ne!(hook::active_loop_mask_ex() & hook::LOOP_EX_AUTO_TP_WAYPOINT, 0);
        state.auto_tp_waypoint = false;
        state.sync_hook_loops();
        check_live(&mut state, menu::SubmenuId::WeaponOptions, "Give Balanced Wheel Loadout");
        check_live(&mut state, menu::SubmenuId::WeaponOptions, "Infinite Ammo");
        check_live(&mut state, menu::SubmenuId::WeaponOptions, "No Reload");
        check_live(&mut state, menu::SubmenuId::WeaponOptions, "One-Hit Kill");
        check_live(&mut state, menu::SubmenuId::WeaponOptions, "Damage Multiplier");
        check_live(&mut state, menu::SubmenuId::ObjectSpooner, "Spooner Mode");
        check_live(&mut state, menu::SubmenuId::MiscOptions, "Meteor Shower Mode");

        // Verify new loop bitmask propagation via sync_hook_loops()
        state.player_invisible = true;
        state.player_seatbelt = true;
        state.player_ignored = true;
        state.wep_inf_ammo = true;
        state.wep_no_reload = true;
        state.wep_one_hit = true;
        state.meteor_shower = true;
        state.spooner_mode = true;
        state.sync_hook_loops();
        let m = hook::active_loop_mask();
        assert_ne!(m & hook::LOOP_INVISIBLE, 0);
        assert_ne!(m & hook::LOOP_SEATBELT, 0);
        assert_ne!(m & hook::LOOP_IGNORED_BY_ALL, 0);
        assert_ne!(m & hook::LOOP_INF_AMMO, 0);
        assert_ne!(m & hook::LOOP_NO_RELOAD, 0);
        assert_ne!(m & hook::LOOP_ONE_HIT_KILL, 0);
        assert_ne!(m & hook::LOOP_METEOR_SHOWER, 0);
        assert_ne!(m & hook::LOOP_SPOONER_MODE, 0);
        // Also verify Spooner HUD renders cleanly without panics when Spooner Mode is active
        renderer.render(&state);
        state.spooner_mode = false;
        state.sync_hook_loops();

        // Optional visual verification dump over real DirectX 12 `frame-3655.png` when `MENYOO_DUMP_DIR` is set!
        if let Ok(dir) = std::env::var("MENYOO_DUMP_DIR") {
            let dir = std::path::PathBuf::from(dir);
            let _ = std::fs::create_dir_all(&dir);
            let bg = postfx::find_default_backdrop(&state.stuff_dir)
                .and_then(|p| postfx::load_png_backdrop(&p, CANVAS_W, CANVAS_H));

            // 1. Pure 1:1 MAFINS Menyoo Classic Cyan Main Menu over real DirectX 12 3D frame!
            state.cfg = config::MenyooConfig::default();
            state.current_sub = menu::SubmenuId::MainMenu;
            state.current_op = 0;
            renderer.render(&state);
            let _ = render::write_preview_bmp_over(
                &renderer.canvas,
                bg.as_deref(),
                PostFxParams::default(),
                &dir.join("menyoo_1to1_main.bmp"),
            );

            // 2. Classic Armory shop banner + rankglobe_21x21_colour green/red toggles!
            state.current_sub = menu::SubmenuId::WeaponOptions;
            state.rapid_fire = true;
            state.wep_inf_ammo = true;
            state.current_op = 1;
            renderer.render(&state);
            let _ = render::write_preview_bmp_over(
                &renderer.canvas,
                bg.as_deref(),
                PostFxParams::default(),
                &dir.join("menyoo_1to1_weapons.bmp"),
            );

            // 3. Studio Presets submenu + Golden Hour 2.39:1 + Breaking News Live Feed ticker + Delay Badge!
            state.current_sub = menu::SubmenuId::StudioPresets;
            state.current_op = 1;
            state.geofence_alert_mode = false;
            state.cfg.uptime_badge = true;
            state.cfg.cinematic_bars = true;
            state.toasts.clear();
            state.push_toast(
                "Live Feed",
                "LIVE",
                "BREAKING: Modders ported Menyoo to DirectX 12 before target engine announced PC.",
                Duration::from_secs(8),
                false,
            );
            renderer.render(&state);
            let _ = render::write_preview_bmp_over(
                &renderer.canvas,
                bg.as_deref(),
                PostFxParams { mode: 4, strength: 0.80, ..PostFxParams::default() },
                &dir.join("menyoo_1to1_quirks_trailer1.bmp"),
            );

            // 4. Vehicle Spawner with Metro Garage shop banner + scrolling footer arrows!
            state.cfg.uptime_badge = false;
            state.cfg.cinematic_bars = false;
            state.toasts.clear();
            state.current_sub = menu::SubmenuId::VehicleSpawner;
            state.current_op = 0;
            renderer.render(&state);
            let _ = render::write_preview_bmp_over(
                &renderer.canvas,
                bg.as_deref(),
                PostFxParams::default(),
                &dir.join("menyoo_1to1_vehicles.bmp"),
            );
        }
    }

    #[test]
    fn gamepad_rb_dpad_left_toggles_open_and_close_repeatedly() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        PREVIEW_FORCED.store(true, Ordering::Release);
        const RB_LEFT: u32 = 0x800 | 0x100;
        const LEFT: u32 = 0x100;
        const DOWN: u32 = 0x80;
        // Start closed
        with_state_mut(|s| s.close_menu());
        assert!(!feed_gamepad_buttons_inner(0, true));
        assert!(!blocks_game_dpad());

        // Plain D-Pad Left while closed must NOT suppress game D-Pad
        assert!(!feed_gamepad_buttons_inner(LEFT, true));
        assert!(!blocks_game_dpad());
        assert!(!feed_gamepad_buttons_inner(0, true));

        // Cycle 1: press RB+Left -> opens, release -> stays open, press Down -> stays open
        assert!(feed_gamepad_buttons_inner(RB_LEFT, true));
        assert!(blocks_game_dpad());
        assert!(feed_gamepad_buttons_inner(0, true));
        assert!(blocks_game_dpad());
        assert!(feed_gamepad_buttons_inner(DOWN, true));
        assert!(blocks_game_dpad());
        assert!(feed_gamepad_buttons_inner(0, true));

        // Close with RB+Left: D-Pad stays suppressed while RB+Left (or trailing Left) is held!
        assert!(!feed_gamepad_buttons_inner(RB_LEFT, true));
        assert!(blocks_game_dpad(), "D-Pad Left must stay suppressed during closing toggle chord");
        assert!(!feed_gamepad_buttons_inner(LEFT, true));
        assert!(
            blocks_game_dpad(),
            "D-Pad Left must stay suppressed if RB is released slightly before D-Pad Left"
        );
        assert!(!feed_gamepad_buttons_inner(0, true));
        assert!(!blocks_game_dpad());

        // Cycle 2: press RB+Left again -> MUST re-open cleanly!
        assert!(feed_gamepad_buttons_inner(RB_LEFT, true));
        assert!(feed_gamepad_buttons_inner(0, true));

        // Close cleanly
        assert!(!feed_gamepad_buttons_inner(RB_LEFT, true));
        assert!(!feed_gamepad_buttons_inner(0, true));
        assert!(!blocks_game_dpad());
    }

    #[test]
    fn blocks_game_vk_arrows_open_key_and_text_prompt_isolation() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        PREVIEW_FORCED.store(true, Ordering::Release);
        let prev_block_all = block_all_game_input_while_open();
        assert!(
            config::MenyooConfig::default().block_all_game_input_while_open,
            "Block ALL Game Input While Menu Open must default ON out of the box"
        );
        clear_capture_close_latch();
        BRIDGE.awaiting_rebind.store(false, Ordering::Relaxed);
        BRIDGE.open_vk.store(0x76, Ordering::Relaxed); // VK_F7
        PAD_TOGGLE_CHORD_ACTIVE.store(false, Ordering::Relaxed);

        // Verify unhooked OS input resolver succeeds on Windows.
        assert!(resolve_real_get_async_key_state().is_some());

        // 1. Menu CLOSED: only open_vk is blocked; arrows, WASD, Enter, Esc, char & D-Pad pass through.
        with_state_mut(|s| {
            s.text_prompt = None;
            s.pending_rebind = None;
            s.close_menu();
        });
        assert!(blocks_game_vk(0x76));
        for vk in [0x25u32, 0x26, 0x27, 0x28, 0x57, 0x41, 0x53, 0x44, 0x0D, 0x08, 0x20, 0x1B] {
            assert!(!blocks_game_vk(vk), "expected vk {vk:#x} unblocked while closed");
        }
        assert!(!blocks_game_char());
        assert!(!blocks_game_dpad());

        // 2a. Default-ON mode (`block_all_game_input_while_open = true`) while OPEN:
        //     ALL keyboard keys, mouse buttons, WM_CHAR, and analog/mouse are blocked for the game!
        set_block_all_game_input_while_open(true);
        with_state_mut(|s| s.open_menu());
        assert!(blocks_game_all_analog_and_mouse());
        for vk in [0x01u32, 0x02, 0x25, 0x26, 0x27, 0x28, 0x57, 0x41, 0x53, 0x44, 0x0D, 0x1B, 0x76] {
            assert!(blocks_game_vk(vk), "expected vk {vk:#x} blocked in default-ON mode while open");
        }
        assert!(blocks_game_char());
        assert!(blocks_game_dpad());

        // 2b. Optional OFF mode (`block_all_game_input_while_open = false`): ONLY Arrow Keys (0x25..=0x28) + open_vk are blocked!
        set_block_all_game_input_while_open(false);
        for vk in [0x25u32, 0x26, 0x27, 0x28, 0x76] {
            assert!(blocks_game_vk(vk), "expected arrow/open vk {vk:#x} blocked while open");
            assert!(blocks_key(vk), "blocks_key must match blocks_game_vk for {vk:#x}");
        }
        for vk in [
            0x57u32, // W
            0x41,    // A
            0x53,    // S
            0x44,    // D
            0x0D,    // VK_RETURN
            0x08,    // VK_BACK
            0x20,    // VK_SPACE
            0x1B,    // VK_ESCAPE
            0x60,    // Numpad 0
            0x62,    // Numpad 2
            0x64,    // Numpad 4
            0x65,    // Numpad 5
            0x66,    // Numpad 6
            0x68,    // Numpad 8
            0x01,    // VK_LBUTTON
            0x02,    // VK_RBUTTON
        ] {
            assert!(!blocks_game_vk(vk), "must NOT block vk {vk:#x} during normal menu navigation");
        }
        assert!(!blocks_game_char(), "must NOT swallow WM_CHAR during normal menu navigation");
        assert!(blocks_game_dpad(), "must mask Controller D-Pad while menu is open");

        // 3. Text prompt active: ENTIRE keyboard (0x08..=0xFE) + WM_CHAR blocked; mouse untouched!
        with_state_mut(|s| s.open_text_prompt(menu::TextPromptKind::CustomCoords));
        for vk in [
            0x08u32, 0x0D, 0x10, 0x1B, 0x20, 0x25, 0x26, 0x27, 0x28, 0x30, 0x39, 0x41, 0x44,
            0x53, 0x57, 0x5A, 0x60, 0x70, 0xBD, 0xBE, 0xFE,
        ] {
            assert!(blocks_game_vk(vk), "expected vk {vk:#x} blocked during text_prompt");
        }
        for mouse_vk in [0x01u32, 0x02, 0x04, 0x05, 0x06] {
            assert!(!blocks_game_vk(mouse_vk), "mouse vk {mouse_vk:#x} must remain unblocked");
        }
        assert!(blocks_game_char());

        // 4. Closing text prompt with Esc/Enter arms brief release latch so Esc never opens Pause Menu!
        arm_capture_close_latch(0x1B);
        with_state_mut(|s| s.handle_text_input(None, false, false, true));
        assert!(blocks_game_vk(0x1B), "closing Esc must remain suppressed during grace latch");
        assert!(blocks_game_vk(0x0D), "keyboard keys stay suppressed during 50ms close grace");
        assert!(blocks_game_char(), "trailing WM_CHAR suppressed during close grace");
        clear_capture_close_latch();
        assert!(!blocks_game_vk(0x1B));
        assert!(!blocks_game_vk(0x57));
        assert!(!blocks_game_char());
        assert!(blocks_game_vk(0x26)); // Up Arrow still blocked while menu remains open

        // 5. Keybind rebind active: entire keyboard (0x08..=0xFE) + WM_CHAR blocked.
        BRIDGE.awaiting_rebind.store(true, Ordering::Relaxed);
        assert!(blocks_game_vk(0x57));
        assert!(blocks_game_vk(0x1B));
        assert!(blocks_game_vk(0x0D));
        assert!(!blocks_game_vk(0x01));
        assert!(blocks_game_char());

        // Cleanup global state for subsequent tests.
        set_block_all_game_input_while_open(prev_block_all);
        BRIDGE.awaiting_rebind.store(false, Ordering::Relaxed);
        clear_capture_close_latch();
        with_state_mut(|s| s.close_menu());
    }

    #[test]
    fn controller_suppressed_during_text_prompt_and_rebind_with_release_latch() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        PREVIEW_FORCED.store(true, Ordering::Release);
        let prev_block_all = block_all_game_input_while_open();
        set_block_all_game_input_while_open(false);
        clear_capture_close_latch();
        BRIDGE.awaiting_rebind.store(false, Ordering::Relaxed);
        PAD_TOGGLE_CHORD_ACTIVE.store(false, Ordering::Relaxed);

        const PAD_A: u32 = 0x0004;
        const PAD_B: u32 = 0x0008;
        const PAD_DOWN: u32 = 0x0080;
        const PAD_LEFT: u32 = 0x0100;
        const PAD_RB: u32 = 0x0800;
        const PAD_L3: u32 = 0x1000;
        const RB_LEFT: u32 = PAD_RB | PAD_LEFT;

        // Start cleanly open on MainMenu row 0.
        with_state_mut(|s| {
            s.text_prompt = None;
            s.pending_rebind = None;
            s.open_menu();
            s.current_sub = menu::SubmenuId::MainMenu;
            s.current_op = 0;
        });
        assert!(!blocks_game_pad_capture());
        assert!(blocks_game_dpad());
        // Normal open-menu mode masks D-Pad + A + B (0x300F), leaving X/Y/LB/RB/Start/Back untouched!
        assert_eq!(xinput_suppressed_buttons_mask(0xFFFF), XINPUT_MENU_NAV_MASK);

        // Normal controller navigation advances selection cleanly.
        assert!(feed_gamepad_buttons_inner(0, true));
        assert!(feed_gamepad_buttons_inner(PAD_DOWN, true));
        assert!(feed_gamepad_buttons_inner(0, true));
        assert_eq!(with_state_mut(|s| s.current_op), 1);

        // 1. Open text_prompt -> full capture (D-Pad + A/B/X/Y/LB/RB/Start/Back = 0xF33F) suppressed!
        with_state_mut(|s| s.open_text_prompt(menu::TextPromptKind::CustomCoords));
        assert!(blocks_game_pad_capture());
        assert!(blocks_game_dpad());
        assert_eq!(
            xinput_suppressed_buttons_mask(0xF3FF),
            XINPUT_CAPTURE_BUTTONS_MASK,
            "text_prompt must suppress 0xF33F while preserving L3/R3 (0x00C0)"
        );
        // Pressing D-Pad Down, B, or RB+D-Pad Left must NOT navigate or close menu behind prompt!
        assert!(feed_gamepad_buttons_inner(PAD_DOWN | PAD_L3, true));
        assert_eq!(
            BRIDGE.pad_buttons.load(Ordering::Relaxed),
            PAD_L3,
            "captured pad buttons (0x0FFF) must be stripped from BRIDGE.pad_buttons"
        );
        assert!(feed_gamepad_buttons_inner(PAD_B, true));
        assert!(feed_gamepad_buttons_inner(RB_LEFT, true));
        assert!(with_state_mut(|s| s.is_open && s.text_prompt.is_some() && s.current_op == 1));

        // Simulate holding A (0x1000) + Start (0x0010) on XInput & A on host pad across prompt close.
        assert_eq!(xinput_suppressed_buttons_mask(0x1010), XINPUT_CAPTURE_BUTTONS_MASK);
        assert!(feed_gamepad_buttons_inner(PAD_A, true));

        // 2. Exit text_prompt -> release latch arms (50 ms grace + per-button hold until released).
        arm_capture_close_latch(0x1B);
        with_state_mut(|s| s.handle_text_input(None, false, false, true));
        assert!(with_state_mut(|s| s.text_prompt.is_none() && s.is_open));

        // Inside 50 ms grace window: ALL 0xF33F stay suppressed & RB+Left cannot close menu.
        assert!(blocks_game_pad_capture());
        assert_eq!(xinput_suppressed_buttons_mask(0xF3FF), XINPUT_CAPTURE_BUTTONS_MASK);
        assert!(feed_gamepad_buttons_inner(RB_LEFT, true));
        assert!(with_state_mut(|s| s.is_open));

        // Keep ONLY X (0x4000) held at the end of grace (slot 0) while slot 1 is idle.
        assert_eq!(xinput_suppressed_buttons_mask_for(0, 0x4000), XINPUT_CAPTURE_BUTTONS_MASK);
        assert_eq!(xinput_suppressed_buttons_mask_for(1, 0x0000), XINPUT_CAPTURE_BUTTONS_MASK);
        assert!(feed_gamepad_buttons_inner(PAD_A, true));

        // Wait just past the 50 ms grace window (still well inside 500 ms max hold cap).
        std::thread::sleep(Duration::from_millis(65));

        // Slot 1 idle must NOT clear Slot 0's held X button!
        assert_eq!(xinput_suppressed_buttons_mask_for(1, 0x8000), XINPUT_MENU_NAV_MASK);
        // Slot 0 holding X (0x4000) + freshly pressed Y (0x8000) + D-Pad Up (0x0001):
        // X stays latched + D-Pad/A/B masked (open menu), while fresh Y is NOT masked!
        assert_eq!(
            xinput_suppressed_buttons_mask_for(0, 0x4000 | 0x8000 | 0x0001),
            0x4000 | XINPUT_MENU_NAV_MASK
        );
        // Host pad still holding A stays stripped and does NOT trigger nav_select!
        let sub_before = with_state_mut(|s| s.current_sub);
        assert!(feed_gamepad_buttons_inner(PAD_A, true));
        assert_eq!(BRIDGE.pad_buttons.load(Ordering::Relaxed) & PAD_A, 0);
        assert_eq!(with_state_mut(|s| s.current_sub), sub_before);

        // Releasing X/A clears the release latch immediately -> back to normal D-Pad+A+B open mode!
        assert_eq!(xinput_suppressed_buttons_mask_for(0, 0x0000), XINPUT_MENU_NAV_MASK);
        assert!(feed_gamepad_buttons_inner(0, true));
        assert!(!blocks_game_pad_capture());
        assert_eq!(xinput_suppressed_buttons_mask(0xFFFF), XINPUT_MENU_NAV_MASK);

        // Controller navigation resumes normally after release.
        assert!(feed_gamepad_buttons_inner(PAD_DOWN, true));
        assert!(feed_gamepad_buttons_inner(0, true));
        assert_eq!(with_state_mut(|s| s.current_op), 2);

        // 3. Keybind rebind active (`pending_rebind = Some(0)`): full 0xF33F + nav suppressed!
        with_state_mut(|s| {
            s.pending_rebind = Some(0);
        });
        assert!(blocks_game_pad_capture());
        assert_eq!(xinput_suppressed_buttons_mask(0xF3FF), XINPUT_CAPTURE_BUTTONS_MASK);
        assert!(feed_gamepad_buttons_inner(PAD_DOWN, true));
        assert!(feed_gamepad_buttons_inner(RB_LEFT, true));
        assert!(with_state_mut(|s| s.is_open && s.pending_rebind == Some(0) && s.current_op == 2));

        // Canceling rebind auto-arms the controller exit release latch!
        with_state_mut(|s| s.cancel_rebind());
        assert!(blocks_game_pad_capture());
        assert_eq!(xinput_suppressed_buttons_mask(0xF3FF), XINPUT_CAPTURE_BUTTONS_MASK);
        assert!(feed_gamepad_buttons_inner(0, true));
        assert_eq!(xinput_suppressed_buttons_mask(0x0000), XINPUT_CAPTURE_BUTTONS_MASK);
        std::thread::sleep(Duration::from_millis(65));
        assert_eq!(xinput_suppressed_buttons_mask(0x0000), XINPUT_MENU_NAV_MASK);
        assert!(feed_gamepad_buttons_inner(0, true));
        assert!(!blocks_game_pad_capture());

        // Cleanup: close menu and confirm closed mode passes everything through.
        set_block_all_game_input_while_open(prev_block_all);
        clear_capture_close_latch();
        with_state_mut(|s| s.close_menu());
        clear_menu_close_nav_latch();
        assert_eq!(xinput_suppressed_buttons_mask(0xFFFF), 0);
        assert!(!blocks_game_dpad());
    }

    #[test]
    fn universal_memory_scanner_finds_live_data_in_any_exe() {
        static SENTINEL: std::sync::atomic::AtomicU32 =
            std::sync::atomic::AtomicU32::new(0x4996_02D2); // 1234567890
        let addr = (&SENTINEL as *const std::sync::atomic::AtomicU32) as usize;
        let base = unsafe {
            windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()) as u64
        };
        assert_ne!(base, 0);
        let mut scanner = trainer::MemScanner::default();
        scanner.scan_type = trainer::ScanType::Int32;
        scanner.target_int = 0x4996_02D2;
        scanner.first_scan(base);
        assert!(
            scanner.hits.iter().any(|h| h.addr == addr),
            "expected universal scanner to find static .data sentinel at {addr:#x}, status={}",
            scanner.last_status
        );
        // Refine after mutating the sentinel -> Changed filter keeps our address!
        SENTINEL.store(0x4996_02D3, Ordering::SeqCst);
        scanner.refine(trainer::ScanFilter::Changed);
        assert!(scanner.hits.iter().any(|h| h.addr == addr));
    }

    #[test]
    fn freecam_keybinds_save_load_and_azerty_preset_work() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = config::MenyooConfig::default();
        assert_eq!(cfg.freecam_fwd_vk, 0x57); // W
        cfg.freecam_fwd_vk = 0x5A; // Z
        cfg.freecam_left_vk = 0x51; // Q
        cfg.freecam_up_vk = 0x45; // E
        cfg.freecam_down_vk = 0x43; // C
        cfg.freecam_toggle_vk = 0x78; // F9
        cfg.save(tmp.path()).expect("save config");

        let loaded = config::MenyooConfig::load(tmp.path());
        assert_eq!(loaded.freecam_fwd_vk, 0x5A);
        assert_eq!(loaded.freecam_left_vk, 0x51);
        assert_eq!(loaded.freecam_up_vk, 0x45);
        assert_eq!(loaded.freecam_down_vk, 0x43);
        assert_eq!(loaded.freecam_toggle_vk, 0x78);
        assert_eq!(config::vk_name(loaded.freecam_toggle_vk), "F9");
    }

    #[test]
    fn xinput_disconnected_backoff_and_telemetry_gates() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        PREVIEW_FORCED.store(true, Ordering::Release);

        // Connected slots poll every tick; disconnected slots back off to 1000 ms (1 Hz).
        assert!(should_probe_xinput_slot(true, 500, 508));
        assert!(should_probe_xinput_slot(false, 0, 10));
        assert!(!should_probe_xinput_slot(false, 1000, 1008));
        assert!(!should_probe_xinput_slot(false, 1000, 1999));
        assert!(should_probe_xinput_slot(false, 1000, 2000));

        // Closed + HUD widgets OFF => zero FPS/memory OS telemetry queries!
        with_state_mut(|s| {
            s.close_menu();
            s.cfg.display_fps = false;
            s.cfg.display_telemetry = false;
        });
        assert!(!wants_fps_telemetry());
        assert!(!wants_memory_telemetry());

        // FPS-only HUD => FPS enabled, OS VRAM/RAM queries remain gated OFF!
        with_state_mut(|s| {
            s.cfg.display_fps = true;
            s.cfg.display_telemetry = false;
        });
        assert!(wants_fps_telemetry());
        assert!(!wants_memory_telemetry());

        // Telemetry HUD => both enabled!
        with_state_mut(|s| {
            s.cfg.display_fps = false;
            s.cfg.display_telemetry = true;
        });
        assert!(wants_fps_telemetry());
        assert!(wants_memory_telemetry());

        // Open menu => both enabled even with HUD widgets OFF!
        with_state_mut(|s| {
            s.cfg.display_fps = false;
            s.cfg.display_telemetry = false;
            s.open_menu();
        });
        assert!(wants_fps_telemetry());
        assert!(wants_memory_telemetry());

        // Restore clean closed state.
        with_state_mut(|s| s.close_menu());
    }

    #[test]
    fn playstation_dualsense_winmm_mapping_and_mouse_delta_guard() {
        // Exact Win64 `mmsystem.h` / `joystickapi.h` ABI layout sizes.
        assert_eq!(std::mem::size_of::<JoyInfoEx>(), 52);
        assert_eq!(std::mem::size_of::<JoyCapsW>(), 728);

        // Auto-detect Sony PlayStation (PS5 DualSense / DualSense Edge / PS4 DS4), Xbox & Generic.
        assert_eq!(classify_joy_pad(0x054C, 0x0CE6), PAD_KIND_PLAYSTATION); // PS5 DualSense
        assert_eq!(classify_joy_pad(0x054C, 0x0DF2), PAD_KIND_PLAYSTATION); // PS5 DualSense Edge
        assert_eq!(classify_joy_pad(0x054C, 0x05C4), PAD_KIND_PLAYSTATION); // PS4 DS4 v1
        assert_eq!(classify_joy_pad(0x054C, 0x09CC), PAD_KIND_PLAYSTATION); // PS4 DS4 v2
        assert_eq!(classify_joy_pad(0x054C, 0x0BA0), PAD_KIND_PLAYSTATION); // DS4 Wireless Dongle
        assert_eq!(classify_joy_pad(0x045E, 0x0B12), PAD_KIND_XBOX);        // Xbox Series X|S
        assert_eq!(classify_joy_pad(0x057E, 0x2009), PAD_KIND_GENERIC);     // Switch Pro

        // DualSense R1 (bit 5) + D-Pad Left (27000) -> RB (0x800) | LEFT (0x100) open chord!
        let mut info = JoyInfoEx::default();
        info.dw_buttons = (1 << 5) | (1 << 1) | (1 << 6); // R1 + Cross + L2
        info.dw_pov = 27000;
        info.dw_xpos = 65535;
        info.dw_ypos = 0; // Up in WinMM -> +1.0 in Menyoo!
        let (mask, lt, rt, lx, ly) = translate_joy_to_bridge(&info, PAD_KIND_PLAYSTATION, true);
        assert_eq!(mask & 0x0900, 0x0900, "R1 + D-Pad Left must map to RB | LEFT");
        assert_eq!(mask & 0x0004, 0x0004, "Cross must map to Select (A)");
        assert_eq!(lt, 255);
        assert_eq!(rt, 0);
        assert!((lx - 1.0).abs() < 1e-3);
        assert!((ly - 1.0).abs() < 1e-3, "WinMM Y=0 (up) must invert to +1.0");

        // Diagonal up-left (31500) + R1 still triggers D-Pad Left cleanly; Circle -> Back (0x8).
        info.dw_buttons = (1 << 5) | (1 << 2) | (1 << 4); // R1 + Circle + L1
        info.dw_pov = 31500;
        info.dw_xpos = 32767;
        info.dw_ypos = 32767;
        let (mask2, lt2, rt2, lx2, ly2) = translate_joy_to_bridge(&info, PAD_KIND_PLAYSTATION, true);
        assert_eq!(mask2 & 0x0140, 0x0140, "31500 diagonal must set Up | Left");
        assert_eq!(mask2 & 0x0008, 0x0008, "Circle must map to Back (B)");
        assert_eq!(mask2 & 0x0400, 0x0400, "L1 must map to LB");
        assert_eq!((lt2, rt2, lx2, ly2), (0, 0, 0.0, 0.0));

        // Stationary mouse cursor parked over the menu never fires hover updates!
        assert!(!mouse_hover_should_dispatch(i32::MIN, i32::MIN, 300, 300, false, false, 0));
        assert!(!mouse_hover_should_dispatch(300, 300, 300, 300, false, false, 0));
        assert!(!mouse_hover_should_dispatch(300, 300, 301, 301, false, false, 0));
        assert!(mouse_hover_should_dispatch(300, 300, 302, 300, false, false, 0));
        assert!(mouse_hover_should_dispatch(300, 300, 300, 300, true, false, 0));
        assert!(mouse_hover_should_dispatch(300, 300, 300, 300, false, false, 120));
    }

    #[test]
    fn freecam_roll_input_supports_qe_xbox_ps5_and_guards_toggle_chord() {
        // Keyboard Q (-1), E (+1), and simultaneous Q+E cancel (0).
        assert_eq!(compute_freecam_roll_input(false, false, 0), 0);
        assert_eq!(compute_freecam_roll_input(true, false, 0), -1);
        assert_eq!(compute_freecam_roll_input(false, true, 0), 1);
        assert_eq!(compute_freecam_roll_input(true, true, 0), 0);

        // Xbox LB (0x0400) / RB (0x0800) and opposing cancel.
        assert_eq!(compute_freecam_roll_input(false, false, 0x0400), -1);
        assert_eq!(compute_freecam_roll_input(false, false, 0x0800), 1);
        assert_eq!(compute_freecam_roll_input(false, false, 0x0400 | 0x0800), 0);
        assert_eq!(compute_freecam_roll_input(true, false, 0x0800), 0);

        // RB + D-Pad Left (0x0800 | 0x0100) is the menu toggle chord -> never triggers roll right!
        assert_eq!(compute_freecam_roll_input(false, false, 0x0800 | 0x0100), 0);

        // PlayStation DualSense L1 (bit 4) / R1 (bit 5) map cleanly via `translate_joy_to_bridge`.
        let mut l1 = JoyInfoEx::default();
        l1.dw_buttons = 1 << 4;
        let (l1_mask, ..) = translate_joy_to_bridge(&l1, PAD_KIND_PLAYSTATION, true);
        assert_eq!(compute_freecam_roll_input(false, false, l1_mask), -1);

        let mut r1 = JoyInfoEx::default();
        r1.dw_buttons = 1 << 5;
        let (r1_mask, ..) = translate_joy_to_bridge(&r1, PAD_KIND_PLAYSTATION, true);
        assert_eq!(compute_freecam_roll_input(false, false, r1_mask), 1);

        // PlayStation R1 + D-Pad Left toggle chord also stays neutral.
        r1.dw_pov = 27000;
        let (r1_left_mask, ..) = translate_joy_to_bridge(&r1, PAD_KIND_PLAYSTATION, true);
        assert_eq!(compute_freecam_roll_input(false, false, r1_left_mask), 0);
    }

    #[test]
    fn dualsense_multi_pad_arbitration_beats_idle_xinput_and_detects_bt_name() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // 1. Bluetooth / adapter DualSense reporting non-Sony wMid still classifies as PlayStation via szPname!
        let bt_name: Vec<u16> = "DualSense Wireless Controller\0".encode_utf16().collect();
        assert_eq!(classify_joy_pad_with_name(0xFFFF, 0x0000, &bt_name), PAD_KIND_PLAYSTATION);
        let ds4_name: Vec<u16> = "Wireless Controller\0".encode_utf16().collect();
        assert_eq!(classify_joy_pad_with_name(0x0000, 0x0000, &ds4_name), PAD_KIND_PLAYSTATION);
        assert_eq!(classify_joy_pad_with_name(0x045E, 0x0B12, &[]), PAD_KIND_XBOX);

        // 2. joy_has_activity detects R1 / D-Pad POV / Cross / Stick while ignoring centered idle.
        let idle_joy = JoyInfoEx::default();
        assert!(!joy_has_activity(&idle_joy, true));
        let mut r1_left = JoyInfoEx::default();
        r1_left.dw_buttons = 1 << 5; // R1
        r1_left.dw_pov = 27000; // D-Pad Left
        assert!(joy_has_activity(&r1_left, true));

        // 3. Idle XInput virtual/Xbox slot NEVER blocks an active PS5 DualSense (WinMM OR RawHID)!
        let idle_xbox = PadSample {
            mask: 0,
            lt: 0,
            rt: 0,
            lx: 0.0,
            ly: 0.0,
            kind: PAD_KIND_XBOX,
            active: false,
            src: PAD_SRC_XINPUT,
        };
        let active_ps_winmm = pad_sample_from_joy(&r1_left, PAD_KIND_PLAYSTATION, true);
        assert!(active_ps_winmm.active);
        assert_eq!(active_ps_winmm.mask, 0x0800 | 0x0100);
        let w1 = choose_winning_pad_sample(Some(idle_xbox), None, Some(active_ps_winmm), None, None, PAD_SRC_XINPUT);
        assert_eq!(w1, Some(active_ps_winmm));

        // 4. After releasing buttons, sticky PlayStation backend stays in control (no glyph flicker!).
        let idle_ps_winmm = pad_sample_from_joy(&idle_joy, PAD_KIND_PLAYSTATION, true);
        let w2 = choose_winning_pad_sample(Some(idle_xbox), None, Some(idle_ps_winmm), None, None, PAD_SRC_WINMM);
        assert_eq!(w2, Some(idle_ps_winmm));

        // 5. Active RawInput HID PlayStation beats idle WinMM and idle XInput immediately!
        let active_ps_hid = PadSample {
            mask: 0x0004, // Cross
            lt: 0,
            rt: 0,
            lx: 0.0,
            ly: 0.0,
            kind: PAD_KIND_PLAYSTATION,
            active: true,
            src: PAD_SRC_RAW_HID,
        };
        let w3 = choose_winning_pad_sample(Some(idle_xbox), None, Some(idle_ps_winmm), Some(active_ps_hid), None, PAD_SRC_XINPUT);
        assert_eq!(w3, Some(active_ps_hid));

        // 6. Active Xbox input still wins immediately over idle PlayStation.
        let active_xbox = PadSample {
            mask: 0x0800 | 0x0100,
            active: true,
            ..idle_xbox
        };
        let w4 = choose_winning_pad_sample(Some(active_xbox), None, Some(idle_ps_winmm), None, None, PAD_SRC_WINMM);
        assert_eq!(w4, Some(active_xbox));

        // 7. Active Host SDL3 DualSense beats idle Xbox XInput immediately!
        note_host_sdl_gamepad_button(10, true); // R1
        note_host_sdl_gamepad_button(13, true); // D-Pad Left
        let sdl_s = read_fresh_host_sdl_sample(monotonic_ms()).expect("fresh host sdl sample");
        assert_eq!(sdl_s.mask, 0x0800 | 0x0100);
        assert!(sdl_s.active);
        let w5 = choose_winning_pad_sample(Some(idle_xbox), None, None, None, Some(sdl_s), PAD_SRC_XINPUT);
        assert_eq!(w5, Some(sdl_s));
        note_host_sdl_gamepad_button(10, false);
        note_host_sdl_gamepad_button(13, false);

        // 8. Lock-free RawHID & Host-XInput snapshot helpers publish fresh readable samples.
        note_raw_hid_gamepad(0x0800 | 0x0100, 0, 200, 0.5, -0.25, PAD_KIND_PLAYSTATION);
        let rh = read_fresh_raw_hid_sample(monotonic_ms()).expect("fresh raw hid sample");
        assert_eq!(rh.mask, 0x0800 | 0x0100);
        assert_eq!(rh.rt, 200);
        assert_eq!(rh.kind, PAD_KIND_PLAYSTATION);
        assert!(rh.active);

        note_host_xinput_gamepad(0x0200 | 0x0004, 10, 255, 16000, 0);
        let hx = read_fresh_host_xinput_sample(monotonic_ms()).expect("fresh host xinput sample");
        assert_eq!(hx.mask, 0x0800 | 0x0100);
        assert_eq!(hx.rt, 255);
        assert!(hx.active);

        // Reset test snapshots so other tests stay isolated.
        RAW_HID_PAD_LAST_MS.store(0, Ordering::Relaxed);
        HOST_XINPUT_LAST_MS.store(0, Ordering::Relaxed);
        HOST_SDL_LAST_MS.store(0, Ordering::Relaxed);
        HOST_SDL_BUTTONS.store(0, Ordering::Relaxed);
        HOST_SDL_RAW_MASK.store(0, Ordering::Relaxed);
        LAST_ACTIVE_PAD_SRC.store(PAD_SRC_NONE, Ordering::Relaxed);
    }

    #[test]
    fn xinput_blocks_dpad_and_ab_while_open_with_clean_close_release_latch() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_en = PREVIEW_FORCED.swap(true, Ordering::SeqCst);
        let prev_block_all = block_all_game_input_while_open();
        set_block_all_game_input_while_open(false);
        clear_menu_close_nav_latch();
        clear_pad_capture_close_latch();

        // Open menu cleanly on MainMenu so pressing B closes it!
        with_state_mut(|s| {
            s.text_prompt = None;
            s.pending_rebind = None;
            s.open_menu();
            s.current_sub = menu::SubmenuId::MainMenu;
            s.current_op = 0;
        });
        let _ = feed_gamepad_buttons(0, true);
        assert!(is_open());

        // While open: D-Pad (0x000F) + A (0x1000) + B (0x2000) are suppressed; X/Y/LB/RB/Start stay untouched!
        let all_btns = 0x000F | 0x1000 | 0x2000 | 0x4000 | 0x8000 | 0x0100 | 0x0200 | 0x0010;
        let mask_open = xinput_suppressed_buttons_mask_for(0, all_btns);
        assert_eq!(mask_open, XINPUT_MENU_NAV_MASK);
        assert_eq!(all_btns & !mask_open, 0x4000 | 0x8000 | 0x0100 | 0x0200 | 0x0010);

        // Press B (0x0008 in bridge -> 0x2000 in XInput) on Main Menu to close Menyoo:
        // While B is STILL physically held right after close, XInput MUST keep suppressing B (0x2000)!
        let _ = feed_gamepad_buttons(0x0008, true);
        assert!(!is_open(), "B on Main Menu should close Menyoo");
        assert_eq!(xinput_suppressed_buttons_mask_for(0, 0x2000), 0x2000, "held B must stay latched after close");
        assert_eq!(xinput_suppressed_buttons_mask_for(0, 0x4000), 0, "unrelated X stays unblocked");

        // Once user releases B (raw=0), the latch clears and a fresh B press passes straight through!
        assert_eq!(xinput_suppressed_buttons_mask_for(0, 0), 0);
        assert_eq!(xinput_suppressed_buttons_mask_for(0, 0x2000), 0, "fresh B after release must pass through");

        // SDL scancodes: UP(82), RETURN(40), BACKSPACE(42), F7(64) blocked while open; WASD(26,4,22,7) untouched!
        let _ = feed_gamepad_buttons(0x800 | 0x100, true);
        let _ = feed_gamepad_buttons(0, true);
        assert!(is_open());
        for sc in [40u32, 42, 79, 80, 81, 82, 90, 92, 93, 94, 96, 98, open_key_sdl_scancode()] {
            if sc != 0 {
                assert!(blocks_game_sdl_scancode(sc), "expected SDL scancode {sc} blocked while open");
            }
        }
        for sc in [26u32, 4, 22, 7, 44, 41] {
            assert!(!blocks_game_sdl_scancode(sc), "expected gameplay SDL scancode {sc} untouched");
        }

        // Cleanup
        let _ = feed_gamepad_buttons(0x800 | 0x100, true);
        let _ = feed_gamepad_buttons(0, true);
        clear_menu_close_nav_latch();
        set_block_all_game_input_while_open(prev_block_all);
        PREVIEW_FORCED.store(prev_en, Ordering::SeqCst);
    }

    #[test]
    fn text_prompt_all_printable_ascii_symbols_and_ipv6_typing() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_en = PREVIEW_FORCED.swap(true, Ordering::SeqCst);

        // 1. Verify EVERY single requested printable ASCII symbol maps cleanly via US fallback
        //    AND via live Win32 `ToUnicodeEx` (US HKL = 0x0409_0409) without mutating keyboard state!
        let cases: &[(usize, bool, char)] = &[
            (0xBA, true, ':'),
            (0xBA, false, ';'),
            (0xDB, false, '['),
            (0xDB, true, '{'),
            (0xDD, false, ']'),
            (0xDD, true, '}'),
            (0xBE, false, '.'),
            (0xBE, true, '>'),
            (0xBD, false, '-'),
            (0xBD, true, '_'),
            (0xBF, false, '/'),
            (0xBF, true, '?'),
            (0x32, true, '@'),
            (0xBB, true, '+'),
            (0xBB, false, '='),
            (0x35, true, '%'),
            (0x31, true, '!'),
            (0x33, true, '#'),
            (0x34, true, '$'),
            (0x36, true, '^'),
            (0x37, true, '&'),
            (0x38, true, '*'),
            (0x39, true, '('),
            (0x30, true, ')'),
            (0xC0, true, '~'),
            (0xC0, false, '`'),
            (0xBC, false, ','),
            (0xBC, true, '<'),
            (0xDE, false, '\''),
            (0xDE, true, '"'),
            (0xDC, false, '\\'),
            (0xDC, true, '|'),
            (0x20, false, ' '),
            // Numpad operators + digits (layout-independent)
            (0x60, false, '0'),
            (0x69, false, '9'),
            (0x6A, false, '*'),
            (0x6B, false, '+'),
            (0x6D, false, '-'),
            (0x6E, false, '.'),
            (0x6F, false, '/'),
            // ABNT2 `/` / `?` / `.`
            (0xC1, false, '/'),
            (0xC1, true, '?'),
            (0xC2, false, '.'),
        ];
        const US_HKL: isize = 0x0409_0409;
        for &(vk, shift, expected) in cases {
            assert!(
                TEXT_PROMPT_PRINTABLE_VKS.contains(&vk),
                "VK {vk:#x} for '{expected}' must be in TEXT_PROMPT_PRINTABLE_VKS"
            );
            assert_eq!(
                vk_to_ascii_us_fallback(vk, shift, false),
                Some(expected),
                "US fallback mismatch for vk={vk:#x} shift={shift}"
            );
            assert_eq!(
                translate_vk_with_hkl(vk, shift, false, false, US_HKL),
                Some(expected),
                "translate_vk_with_hkl(US) mismatch for vk={vk:#x} shift={shift}"
            );
        }

        // CapsLock toggles A-Z case without shifting symbols!
        assert_eq!(vk_to_ascii_us_fallback(0x41, false, false), Some('a'));
        assert_eq!(vk_to_ascii_us_fallback(0x41, true, false), Some('A'));
        assert_eq!(vk_to_ascii_us_fallback(0x41, false, true), Some('A'));
        assert_eq!(vk_to_ascii_us_fallback(0x41, true, true), Some('a'));
        assert_eq!(vk_to_ascii_us_fallback(0xBA, false, true), Some(';'));
        assert_eq!(vk_to_ascii_us_fallback(0xBA, true, true), Some(':'));

        // 2. End-to-end keystroke simulation typing `[2001:db8::1]:27015` into `CoopJoinAddr`!
        let mut state = MenyooState::new();
        state.open_text_prompt(menu::TextPromptKind::CoopJoinAddr);
        state.text_prompt.as_mut().unwrap().buffer.clear();
        let ipv6_keys: &[(usize, bool)] = &[
            (0xDB, false), // [
            (0x32, false), // 2
            (0x30, false), // 0
            (0x30, false), // 0
            (0x31, false), // 1
            (0xBA, true),  // :
            (0x44, false), // d
            (0x42, false), // b
            (0x38, false), // 8
            (0xBA, true),  // :
            (0xBA, true),  // :
            (0x31, false), // 1
            (0xDD, false), // ]
            (0xBA, true),  // :
            (0x32, false), // 2
            (0x37, false), // 7
            (0x30, false), // 0
            (0x31, false), // 1
            (0x35, false), // 5
        ];
        for &(vk, shift) in ipv6_keys {
            let ch = translate_vk_with_hkl(vk, shift, false, false, US_HKL)
                .expect("expected printable char");
            state.handle_text_input(Some(ch), false, false, false);
        }
        assert_eq!(
            state.text_prompt.as_ref().unwrap().buffer,
            "[2001:db8::1]:27015"
        );

        // Clean up active text prompt flag on shared BRIDGE.
        state.handle_text_input(None, false, false, true);
        PREVIEW_FORCED.store(prev_en, Ordering::SeqCst);
    }

    #[test]
    fn text_prompt_clipboard_paste_sanitizes_ipv6_and_respects_max_len() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_en = PREVIEW_FORCED.swap(true, Ordering::SeqCst);

        // 1. Sanitizes CR/LF/tabs/control chars/non-ASCII and trims outer whitespace while
        //    preserving every printable ASCII symbol!
        assert_eq!(
            sanitize_clipboard_paste("  [2001:db8::1]:27015\r\n", 48),
            "[2001:db8::1]:27015"
        );
        assert_eq!(
            sanitize_clipboard_paste("\t[::1]:7788\x07\x00\n", 48),
            "[::1]:7788"
        );
        assert_eq!(
            sanitize_clipboard_paste("a:b[c]d.e-f_g/h@i+j=k%l!m#n$o^p&q*r(s)t~u?v,w;x'y\"z\\|", 64),
            "a:b[c]d.e-f_g/h@i+j=k%l!m#n$o^p&q*r(s)t~u?v,w;x'y\"z\\|"
        );
        // Preserves internal space while trimming outer spaces/newlines.
        assert_eq!(
            sanitize_clipboard_paste("  Neon Gold_2026! \r\n", 48),
            "Neon Gold_2026!"
        );
        // Truncates cleanly to `max_append`.
        assert_eq!(sanitize_clipboard_paste("0123456789ABCDEF", 8), "01234567");
        assert_eq!(sanitize_clipboard_paste("\r\n\t\x00", 48), "");

        // 2. `apply_pasted_text_to_state` pastes IPv6 into `CoopJoinAddr` & respects 48-char cap!
        let mut state = MenyooState::new();
        state.open_text_prompt(menu::TextPromptKind::CoopJoinAddr);
        state.text_prompt.as_mut().unwrap().buffer.clear();
        let added = apply_pasted_text_to_state(&mut state, "  [2001:db8::1]:27015\r\n");
        assert_eq!(added, 19);
        assert_eq!(
            state.text_prompt.as_ref().unwrap().buffer,
            "[2001:db8::1]:27015"
        );

        // Pasting a huge 100-char string never exceeds `MAX_COOP_JOIN_ADDR_LEN` (64) on `CoopJoinAddr`!
        let huge = "A".repeat(100);
        let added2 = apply_pasted_text_to_state(&mut state, &huge);
        assert_eq!(added2, MAX_COOP_JOIN_ADDR_LEN - 19);
        assert_eq!(state.text_prompt.as_ref().unwrap().buffer.len(), MAX_COOP_JOIN_ADDR_LEN);
        assert_eq!(apply_pasted_text_to_state(&mut state, "more"), 0);

        // Standard prompts (e.g. `VehicleSearch`) keep the 48-char cap cleanly!
        state.open_text_prompt(menu::TextPromptKind::VehicleSearch);
        state.text_prompt.as_mut().unwrap().buffer.clear();
        let added_std = apply_pasted_text_to_state(&mut state, &huge);
        assert_eq!(added_std, MAX_TEXT_PROMPT_LEN);
        assert_eq!(state.text_prompt.as_ref().unwrap().buffer.len(), MAX_TEXT_PROMPT_LEN);

        // 3. Synthetic `WM_CHAR` (`scancode == 0`) queue accepts printable ASCII only when prompt active.
        TEXT_PROMPT_ACTIVE.store(true, Ordering::Release);
        push_synthetic_text_char(':');
        push_synthetic_text_char('[');
        push_synthetic_text_char(']');
        push_synthetic_text_char('\r'); // control char ignored
        push_synthetic_text_char('\x1B'); // control char ignored
        let mut drained = Vec::new();
        drain_synthetic_text_chars(&mut drained);
        assert_eq!(drained, vec![':', '[', ']']);

        // Ignored when prompt is inactive!
        TEXT_PROMPT_ACTIVE.store(false, Ordering::Release);
        push_synthetic_text_char(':');
        drain_synthetic_text_chars(&mut drained);
        assert!(drained.is_empty());

        // Cleanup
        state.handle_text_input(None, false, false, true);
        PREVIEW_FORCED.store(prev_en, Ordering::SeqCst);
    }

    #[test]
    fn ctrl_f_global_menu_search_blocks_f_only_with_ctrl_when_open() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_en = PREVIEW_FORCED.swap(true, Ordering::SeqCst);
        let prev_block_all = block_all_game_input_while_open();
        set_block_all_game_input_while_open(false);
        clear_capture_close_latch();
        BRIDGE.awaiting_rebind.store(false, Ordering::Relaxed);

        // 1. Menu CLOSED: neither plain `F` nor `Ctrl+F` is blocked!
        with_state_mut(|s| {
            s.text_prompt = None;
            s.pending_rebind = None;
            s.close_menu();
        });
        assert!(!blocks_game_vk_with_ctrl(0x46, false));
        assert!(!blocks_game_vk_with_ctrl(0x46, true));
        assert!(!blocks_game_sdl_scancode_with_ctrl(9, false));
        assert!(!blocks_game_sdl_scancode_with_ctrl(9, true));

        // 2. Menu OPEN (OFF mode): plain `F` passes through to the game, while `Ctrl+F` blocks `F` (VK & SDL)!
        with_state_mut(|s| s.open_menu());
        assert!(!blocks_game_vk_with_ctrl(0x46, false), "plain F must pass through while open in OFF mode");
        assert!(blocks_game_vk_with_ctrl(0x46, true), "Ctrl+F must block F from reaching game");
        assert!(!blocks_game_sdl_scancode_with_ctrl(9, false), "plain SDL F must pass through in OFF mode");
        assert!(blocks_game_sdl_scancode_with_ctrl(9, true), "Ctrl+F must block SDL F");

        // 2b. Default-ON mode: both plain `F` and `Ctrl+F` are blocked from reaching game while open!
        set_block_all_game_input_while_open(true);
        assert!(blocks_game_vk_with_ctrl(0x46, false));
        assert!(blocks_game_vk_with_ctrl(0x46, true));
        assert!(blocks_game_sdl_scancode_with_ctrl(9, false));
        assert!(blocks_game_sdl_scancode_with_ctrl(9, true));

        // 3. Triggering Global Menu Search opens `TextPromptKind::GlobalMenuSearch` & captures input.
        with_state_mut(|s| s.trigger_global_menu_search());
        assert!(with_state_mut(|s| {
            s.text_prompt
                .as_ref()
                .is_some_and(|p| p.kind == menu::TextPromptKind::GlobalMenuSearch)
        }));
        assert!(blocks_game_vk(0x46));
        assert!(blocks_game_char());

        // Cleanup
        with_state_mut(|s| {
            s.handle_text_input(None, false, false, true);
            s.close_menu();
        });
        clear_capture_close_latch();
        set_block_all_game_input_while_open(prev_block_all);
        PREVIEW_FORCED.store(prev_en, Ordering::SeqCst);
    }

    #[test]
    fn block_all_game_input_while_open_blocks_all_kbd_mouse_and_pad_cleanly() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_en = PREVIEW_FORCED.swap(true, Ordering::SeqCst);
        let prev_block_all = block_all_game_input_while_open();
        assert!(
            config::MenyooConfig::default().block_all_game_input_while_open,
            "Block ALL Game Input While Menu Open must default ON out of the box"
        );
        clear_capture_close_latch();
        clear_menu_close_nav_latch();

        with_state_mut(|s| {
            s.text_prompt = None;
            s.pending_rebind = None;
            s.open_menu();
        });

        // 1. Optional OFF mode: driving/gameplay keys, mouse buttons, and X/Y/LB/RB/sticks stay untouched!
        set_block_all_game_input_while_open(false);
        assert!(!blocks_game_all_analog_and_mouse());
        for vk in [0x01u32, 0x02, 0x57, 0x41, 0x53, 0x44, 0x20, 0x1B] {
            assert!(!blocks_game_vk(vk), "VK {vk:#x} must pass through when block_all=false");
        }
        assert!(!blocks_game_char());
        assert!(!blocks_game_sdl_scancode(26)); // W
        assert!(!blocks_game_sdl_gamepad_button(2)); // X/Square
        assert_eq!(xinput_suppressed_buttons_mask_for(0, 0xFFFF), XINPUT_MENU_NAV_MASK);

        // 2. Default ON mode while open: ALL keyboard keys, mouse buttons, WM_CHAR, SDL scancodes,
        //    ALL SDL gamepad buttons (0..=14), and ALL XInput buttons (0xFFFF) are blocked!
        set_block_all_game_input_while_open(true);
        assert!(blocks_game_all_analog_and_mouse());
        for vk in [0x01u32, 0x02, 0x04, 0x05, 0x06, 0x57, 0x41, 0x53, 0x44, 0x20, 0x0D, 0x1B, 0xBA] {
            assert!(blocks_game_vk(vk), "VK {vk:#x} must be blocked when block_all=true & open");
        }
        assert!(blocks_game_char());
        for sc in [4u32, 7, 22, 26, 41, 44, 82] {
            assert!(blocks_game_sdl_scancode(sc), "SDL scancode {sc} must be blocked");
        }
        for btn in 0..=14 {
            assert!(blocks_game_sdl_gamepad_button(btn), "SDL pad btn {btn} must be blocked");
        }
        assert_eq!(xinput_suppressed_buttons_mask_for(0, 0xFFFF), 0xFFFF);

        // 3. Closing menu restores all gameplay input cleanly even while setting stays ON!
        with_state_mut(|s| s.close_menu());
        clear_menu_close_nav_latch();
        assert!(!blocks_game_all_analog_and_mouse());
        for vk in [0x01u32, 0x02, 0x57, 0x41, 0x53, 0x44, 0x20] {
            assert!(!blocks_game_vk(vk), "VK {vk:#x} must unblock immediately after menu close");
        }
        assert!(!blocks_game_char());
        assert!(!blocks_game_sdl_scancode(26));
        assert!(!blocks_game_sdl_gamepad_button(2));
        assert_eq!(xinput_suppressed_buttons_mask_for(0, 0x4000), 0);

        // Cleanup
        set_block_all_game_input_while_open(prev_block_all);
        clear_menu_close_nav_latch();
        PREVIEW_FORCED.store(prev_en, Ordering::SeqCst);
    }

    #[test]
    fn wndproc_open_key_toggles_cleanly_without_double_toggle() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_en = PREVIEW_FORCED.swap(true, Ordering::SeqCst);
        PENDING_WNDPROC_OPEN.store(false, Ordering::Release);
        PENDING_WNDPROC_RELOAD.store(false, Ordering::Release);
        LAST_POLL_OPEN_MS.store(0, Ordering::Relaxed);
        LAST_WNDPROC_OPEN_MS.store(0, Ordering::Relaxed);

        with_state_mut(|s| {
            s.text_prompt = None;
            s.pending_rebind = None;
            s.close_menu();
        });
        assert!(!is_open());

        // Simulate `WM_KEYDOWN(F7)` delivered to the subclassed swapchain HWND.
        notify_wndproc_open_key(false);
        poll_keyboard_now();
        assert!(is_open(), "WndProc open key edge must open Menyoo cleanly");

        // Verify a duplicate `WM_KEYDOWN` right after a poll toggle within 160ms is ignored!
        LAST_POLL_OPEN_MS.store(monotonic_ms(), Ordering::Relaxed);
        notify_wndproc_open_key(false);
        poll_keyboard_now();
        assert!(is_open(), "duplicate WndProc edge within 160ms of poll edge must not double-toggle");

        // Cleanup
        with_state_mut(|s| s.close_menu());
        PENDING_WNDPROC_OPEN.store(false, Ordering::Release);
        LAST_POLL_OPEN_MS.store(0, Ordering::Relaxed);
        LAST_WNDPROC_OPEN_MS.store(0, Ordering::Relaxed);
        PREVIEW_FORCED.store(prev_en, Ordering::SeqCst);
    }

    #[test]
    fn clipboard_unicode_write_and_read_roundtrip() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = read_clipboard_unicode_text();
        let sample = "[2001:db8:cafe:1234::5678]:7788";
        if write_clipboard_unicode_text(sample) {
            assert_eq!(read_clipboard_unicode_text().as_deref(), Some(sample));
            if let Some(old) = prev {
                let _ = write_clipboard_unicode_text(&old);
            }
        }
    }

    #[test]
    fn v313_winmm_non_pov_zero_and_open_menu_stuck_direction_never_infinite_scroll() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_en = PREVIEW_FORCED.swap(true, Ordering::SeqCst);

        // 1. Non-POV WinMM HID device (e.g. analog keyboard / pedal / vJoy without `JOYCAPS_HASPOV`)
        //    reporting `dw_pov == 0` MUST decode as `mask == 0` & `active == false`, NEVER D-Pad Up!
        let mut non_pov = JoyInfoEx::default();
        non_pov.dw_pov = 0;
        let (mask_no_pov, lt, rt, lx, ly) = translate_joy_to_bridge(&non_pov, PAD_KIND_GENERIC, false);
        assert_eq!(mask_no_pov, 0, "dw_pov==0 without JOYCAPS_HASPOV must NEVER decode as D-Pad Up");
        assert_eq!((lt, rt, lx, ly), (0, 0, 0.0, 0.0));
        assert!(!joy_has_activity(&non_pov, false));
        let non_pov_sample = pad_sample_from_joy(&non_pov, PAD_KIND_GENERIC, false);
        assert!(!non_pov_sample.active);

        // Genuine POV device (`has_pov == true`) with `dw_pov == 0` still decodes D-Pad Up cleanly.
        let (mask_with_pov, ..) = translate_joy_to_bridge(&non_pov, PAD_KIND_PLAYSTATION, true);
        assert_eq!(mask_with_pov, 0x0040);
        assert!(joy_has_activity(&non_pov, true));

        // 2. Anti-phantom-scroll guard: even if `D-Pad Up (0x0040)` is ALREADY stuck HIGH before
        //    Menyoo opens (via F7 OR via RB + Left), opening the menu MUST NOT scroll or latch repeat!
        const PAD_UP: u32 = 0x0040;
        const PAD_DOWN: u32 = 0x0080;
        with_state_mut(|s| {
            s.text_prompt = None;
            s.pending_rebind = None;
            s.close_menu();
        });
        let _ = feed_gamepad_buttons_inner(PAD_UP, true);
        with_state_mut(|s| {
            s.open_menu();
            s.current_sub = menu::SubmenuId::MainMenu;
            s.current_op = 2;
        });
        for _ in 0..16 {
            assert!(feed_gamepad_buttons_inner(PAD_UP, true));
        }
        assert_eq!(
            with_state_mut(|s| s.current_op),
            2,
            "pre-held / stuck D-Pad Up on menu open must NEVER scroll"
        );
        // Releasing and pressing D-Pad Down fresh immediately navigates normally!
        assert!(feed_gamepad_buttons_inner(0, true));
        assert!(feed_gamepad_buttons_inner(PAD_DOWN, true));
        assert!(feed_gamepad_buttons_inner(0, true));
        assert_eq!(with_state_mut(|s| s.current_op), 3);

        // 3. Keyboard `PressTimer` also ignores pre-held Up Arrow on closed -> open transition,
        //    and resets cleanly after `notify_focus_lost()` (`Alt+Tab`)!
        let mut kb_timer = PressTimer::default();
        let kb_sync = AtomicBool::new(true);
        let mut state = MenyooState::new();
        state.open_menu();
        state.current_sub = menu::SubmenuId::MainMenu;
        state.current_op = 4;
        for _ in 0..8 {
            kb_timer.step(false, true, false, false, false, false, false, false, &kb_sync, &mut state);
        }
        assert_eq!(state.current_op, 4, "pre-held Up Arrow must NEVER scroll on open");
        // Release, then fresh Down tap moves 4 -> 5.
        kb_timer.step(false, false, false, false, false, false, false, false, &kb_sync, &mut state);
        kb_timer.step(false, false, true, false, false, false, false, false, &kb_sync, &mut state);
        assert_eq!(state.current_op, 5);
        assert_eq!(kb_timer.held_dir, 2);

        // 4. `notify_focus_lost()` clears ALL transient latches, wheel deltas & snooped pad masks!
        PENDING_WHEEL.store(240, Ordering::Relaxed);
        PAD_TOGGLE_CHORD_ACTIVE.store(true, Ordering::Relaxed);
        PREV_MOUSE_CX.store(500, Ordering::Relaxed);
        PREV_MOUSE_CY.store(300, Ordering::Relaxed);
        note_host_sdl_gamepad_button(11, true);
        note_raw_hid_gamepad(PAD_UP, 0, 0, 0.0, 0.0, PAD_KIND_PLAYSTATION);
        note_host_xinput_gamepad(0x0001, 0, 0, 0, 0);
        arm_capture_close_latch(0x1B);
        notify_wndproc_open_key(false);

        notify_focus_lost();
        assert!(PENDING_FOCUS_RESET.swap(false, Ordering::AcqRel));
        reset_focus_input_state(false);

        assert_eq!(PENDING_WHEEL.load(Ordering::Relaxed), 0);
        assert!(!PAD_TOGGLE_CHORD_ACTIVE.load(Ordering::Relaxed));
        assert_eq!(PREV_MOUSE_CX.load(Ordering::Relaxed), i32::MIN);
        assert_eq!(PREV_MOUSE_CY.load(Ordering::Relaxed), i32::MIN);
        assert_eq!(HOST_SDL_BUTTONS.load(Ordering::Relaxed), 0);
        assert_eq!(HOST_SDL_RAW_MASK.load(Ordering::Relaxed), 0);
        assert_eq!(RAW_HID_PAD_MASK.load(Ordering::Relaxed), 0);
        assert_eq!(HOST_XINPUT_BUTTONS.load(Ordering::Relaxed), 0);
        assert!(!PENDING_WNDPROC_OPEN.load(Ordering::Acquire));
        assert_eq!(CAPTURE_CLOSE_VK.load(Ordering::Acquire), 0);

        // Cleanup
        with_state_mut(|s| s.close_menu());
        let _ = feed_gamepad_buttons_inner(0, true);
        PREVIEW_FORCED.store(prev_en, Ordering::SeqCst);
    }

    #[test]
    fn v314_present_hotpath_stick_drift_hotplug_and_dpi_mouse_mapping() {
        let _guard = TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_en = PREVIEW_FORCED.swap(true, Ordering::SeqCst);

        // 1. Stock `live_postfx_params()` returns `None` cleanly via fast integer path,
        //    and returns live params immediately once a Vision Hax preset is selected.
        BRIDGE.vision_preset.store(0, Ordering::Relaxed);
        BRIDGE.postfx_exposure_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        BRIDGE.postfx_contrast_bits.store(1.0f32.to_bits(), Ordering::Relaxed);
        BRIDGE.postfx_saturation_bits.store(1.0f32.to_bits(), Ordering::Relaxed);
        assert!(live_postfx_params().is_none());
        BRIDGE.vision_preset.store(1, Ordering::Relaxed);
        BRIDGE.vision_strength_bits.store(0.8f32.to_bits(), Ordering::Relaxed);
        assert!(live_postfx_params().is_some());
        BRIDGE.vision_preset.store(0, Ordering::Relaxed);
        assert!(live_postfx_params().is_none());

        // 2. Strict >= 0.50 / 16384 analog stick drift & trigger arbitration thresholds across
        //    XInput, WinMM, and RawHID so mild stick drift NEVER hijacks controller focus!
        let mut x_drift = XInputState::default();
        x_drift.gamepad.s_thumb_lx = 16_384; // exactly 50% -> still ignored for arbitration!
        x_drift.gamepad.s_thumb_ly = -14_000;
        x_drift.gamepad.b_left_trigger = 40;
        assert!(!xinput_has_activity(&x_drift));
        x_drift.gamepad.s_thumb_lx = 16_385;
        assert!(xinput_has_activity(&x_drift));

        let mut j_drift = JoyInfoEx::default();
        j_drift.dw_xpos = 32767 + 16_384;
        j_drift.dw_ypos = 32767 - 15_000;
        assert!(!joy_has_activity(&j_drift, true));
        j_drift.dw_xpos = 32767 + 16_500;
        assert!(joy_has_activity(&j_drift, true));

        // RawHID mild drift (0.49) stays inactive; >= 0.50 activates cleanly; mild drift
        // on idle Xbox cannot steal arbitration from sticky PlayStation DualSense!
        note_raw_hid_gamepad(0, 30, 30, 0.49, -0.45, PAD_KIND_PLAYSTATION);
        let rh_idle = read_fresh_raw_hid_sample(monotonic_ms()).expect("fresh raw hid");
        assert!(!rh_idle.active, "RawHID stick < 0.50 and trigger < 48 must stay idle");
        note_raw_hid_gamepad(0, 0, 0, 0.51, 0.0, PAD_KIND_PLAYSTATION);
        let rh_act = read_fresh_raw_hid_sample(monotonic_ms()).expect("fresh raw hid");
        assert!(rh_act.active);

        // 3. Stale snooped SDL / RawHID / Host-XInput buffers actively zero their button masks
        //    on BT/USB unplug timeout so stale held buttons can NEVER resurrect later!
        note_host_sdl_gamepad_button(11, true);
        note_raw_hid_gamepad(0x0040, 200, 0, 0.8, 0.0, PAD_KIND_PLAYSTATION);
        note_host_xinput_gamepad(0x0001, 200, 0, 25000, 0);
        let future = monotonic_ms().saturating_add(2000);
        assert!(read_fresh_host_sdl_sample(future).is_none());
        assert!(read_fresh_raw_hid_sample(future).is_none());
        assert!(read_fresh_host_xinput_sample(future).is_none());
        assert_eq!(HOST_SDL_BUTTONS.load(Ordering::Relaxed), 0);
        assert_eq!(HOST_SDL_RAW_MASK.load(Ordering::Relaxed), 0);
        assert_eq!(RAW_HID_PAD_MASK.load(Ordering::Relaxed), 0);
        assert_eq!(HOST_XINPUT_BUTTONS.load(Ordering::Relaxed), 0);

        // 4. Multi-monitor / mixed-DPI / ultrawide / minimized mouse coordinate mapping!
        assert_eq!(map_client_point_to_canvas(0, 0, 0, 0), None);
        assert_eq!(map_client_point_to_canvas(-10, 50, 1920, 1080), None);
        assert_eq!(map_client_point_to_canvas(1920, 500, 1920, 1080), None);
        assert_eq!(map_client_point_to_canvas(960, 540, 1920, 1080), Some((960, 540)));
        assert_eq!(map_client_point_to_canvas(1920, 1080, 3840, 2160), Some((960, 540)));
        assert_eq!(map_client_point_to_canvas(1720, 720, 3440, 1440), Some((960, 540)));
        assert_eq!(map_client_point_to_canvas(2560, 720, 5120, 1440), Some((960, 540)));
        assert_eq!(
            map_client_point_to_canvas(3839, 2159, 3840, 2160),
            Some((CANVAS_W as i32 - 1, CANVAS_H as i32 - 1))
        );

        // 5. Post-close D-Pad release latch protects Joystick-Hat / RawHID hosts from trailing
        //    phone-bleed if D-Pad Up is held across close, then clears immediately upon release!
        with_state_mut(|s| s.close_menu());
        arm_menu_close_nav_latch(0x0040); // D-Pad Up held when menu closes
        assert!(blocks_game_dpad(), "blocks_game_dpad must stay latched until D-Pad Up releases");
        note_raw_hid_gamepad(0, 0, 0, 0.0, 0.0, PAD_KIND_PLAYSTATION); // Physical release
        assert!(!blocks_game_dpad(), "releasing D-Pad Up on RawHID must clear close latch immediately");
        RAW_HID_PAD_LAST_MS.store(0, Ordering::Release);

        PREVIEW_FORCED.store(prev_en, Ordering::SeqCst);
    }
}
