//! Experimental host-authoritative world sync for P2P Co-Op ("the host is the server").
//!
//! The host scans the NPCs, traffic and police around every player and sends compact snapshots
//! (`PKT_WORLD`, 10 Hz, split in <= 1.2 KB chunks). A client that receives them empties its own
//! world (density 0, no wanted level) and shows copies of the host's entities instead, so both
//! players see the same people, cars and cops in the same places.
//!
//! This module only holds the wire format and the shared in/out boxes; `hook.rs` does the game
//! side (scanning, spawning, moving) and `coop.rs` the sockets.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::coop::{COOP_MAGIC, COOP_PROTO_VER};

pub const PKT_WORLD: u8 = 4;
pub const WORLD_HDR: usize = 16;
pub const WORLD_ENT_SIZE: usize = 48;
/// 16 + 24 * 48 = 1168 bytes: fits a VPN (Radmin / Hamachi) MTU without IP fragmentation.
pub const WORLD_PER_CHUNK: usize = 24;
pub const WORLD_MAX_CHUNK: usize = WORLD_HDR + WORLD_PER_CHUNK * WORLD_ENT_SIZE;

pub const KIND_PED: u8 = 0;
pub const KIND_VEH: u8 = 1;

pub const WF_DEAD: u8 = 1 << 0;
pub const WF_IN_VEH: u8 = 1 << 1;
pub const WF_DRIVER: u8 = 1 << 2;
/// The host told this NPC to put its hands up (someone aims at it).
pub const WF_HANDSUP: u8 = 1 << 3;
/// The host told this NPC to cower (shots near it).
pub const WF_COWER: u8 = 1 << 4;
/// The real NPC is firing its gun right now (EzsMenu 27+): its copy fires too, at `target`.
pub const WF_FIRING: u8 = 1 << 5;

/// How a player is named in `WorldEntity::target`: the low 16 bits of its peer id (never 0).
pub fn player_code(peer_id: u32) -> u16 {
    (peer_id as u16).max(1)
}

/// Client -> host: what the client did to the host's NPCs (its copies of them).
pub const PKT_WORLD_EVT: u8 = 5;
const EVT_HDR: usize = 12;
const EVT_SIZE: usize = 12;
const EVT_MAX: usize = 32;
/// The client killed this NPC (shot it, ran it over...).
pub const EVT_KILL: u8 = 1;
/// The client hurt this NPC (`value` = health lost).
pub const EVT_HURT: u8 = 2;

/// One thing a client did to a host NPC.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldEvent {
    pub kind: u8,
    /// The NPC's id in the host's snapshots.
    pub id: u32,
    pub value: f32,
}

/// `MYCP`, ver, kind 5, count, pad, sender peer id, then 12 bytes per event.
pub fn encode_events(peer_id: u32, evs: &[WorldEvent]) -> Vec<u8> {
    let n = evs.len().min(EVT_MAX);
    let mut b = vec![0u8; EVT_HDR + n * EVT_SIZE];
    b[0..4].copy_from_slice(&COOP_MAGIC);
    b[4] = COOP_PROTO_VER;
    b[5] = PKT_WORLD_EVT;
    b[6] = n as u8;
    b[8..12].copy_from_slice(&peer_id.to_le_bytes());
    for (i, e) in evs.iter().take(n).enumerate() {
        let o = EVT_HDR + i * EVT_SIZE;
        b[o] = e.kind;
        b[o + 4..o + 8].copy_from_slice(&e.id.to_le_bytes());
        b[o + 8..o + 12].copy_from_slice(&e.value.to_le_bytes());
    }
    b
}

pub fn is_world_event(buf: &[u8]) -> bool {
    buf.len() >= EVT_HDR && buf[0..4] == COOP_MAGIC && buf[4] == COOP_PROTO_VER && buf[5] == PKT_WORLD_EVT
}

/// `(sender peer id, events)`; bad entries are dropped.
pub fn decode_events(buf: &[u8]) -> Option<(u32, Vec<WorldEvent>)> {
    if !is_world_event(buf) {
        return None;
    }
    let n = usize::from(buf[6]);
    if n > EVT_MAX || buf.len() < EVT_HDR + n * EVT_SIZE {
        return None;
    }
    let u32_at = |o: usize| u32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
    let out = (0..n)
        .map(|i| {
            let o = EVT_HDR + i * EVT_SIZE;
            WorldEvent {
                kind: buf[o],
                id: u32_at(o + 4),
                value: f32::from_le_bytes([buf[o + 8], buf[o + 9], buf[o + 10], buf[o + 11]]),
            }
        })
        .filter(|e| {
            e.id != 0
                && (e.kind == EVT_KILL || e.kind == EVT_HURT)
                && e.value.is_finite()
                && (0.0..=10_000.0).contains(&e.value)
        })
        .collect();
    Some((u32_at(8), out))
}

/// One replicated host entity.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WorldEntity {
    pub id: u32,
    pub kind: u8,
    pub flags: u8,
    pub model: u64,
    pub pos: [f32; 3],
    pub heading_deg: f32,
    pub vel: [f32; 3],
    /// `id` of the vehicle this ped sits in (`WF_IN_VEH`).
    pub veh_id: u32,
    /// A ped on foot: the weapon in its hand (32-bit hash, 0 = none). Sent where `veh_id` goes
    /// (a ped on foot has none), so older versions just ignore it.
    pub weapon: u32,
    /// The player this NPC is shooting at (`player_code`), 0 = nobody. Bytes 6..8 (unused before).
    pub target: u16,
}

/// A ped not sitting in a vehicle (its last 4 bytes carry its weapon, not a vehicle id).
fn ped_on_foot(kind: u8, flags: u8) -> bool {
    kind == KIND_PED && (flags & WF_IN_VEH) == 0
}

/// Splits a snapshot into wire chunks. `sent_ms` is the host's co-op clock when the snapshot was
/// taken (header bytes 12..16; 0 = no clock, what older versions send).
pub fn encode_snapshot(seq: u16, sent_ms: u32, ents: &[WorldEntity]) -> Vec<Vec<u8>> {
    let chunks: Vec<&[WorldEntity]> = if ents.is_empty() {
        vec![&[][..]]
    } else {
        ents.chunks(WORLD_PER_CHUNK).collect()
    };
    let total = chunks.len().min(255) as u8;
    let mut out = Vec::with_capacity(chunks.len());
    for (ci, part) in chunks.iter().enumerate().take(255) {
        let mut buf = vec![0u8; WORLD_HDR + part.len() * WORLD_ENT_SIZE];
        buf[0..4].copy_from_slice(&COOP_MAGIC);
        buf[4] = COOP_PROTO_VER;
        buf[5] = PKT_WORLD;
        buf[6..8].copy_from_slice(&seq.to_le_bytes());
        buf[8] = ci as u8;
        buf[9] = total;
        buf[10] = part.len() as u8;
        buf[12..16].copy_from_slice(&sent_ms.to_le_bytes());
        for (i, e) in part.iter().enumerate() {
            let o = WORLD_HDR + i * WORLD_ENT_SIZE;
            buf[o..o + 4].copy_from_slice(&e.id.to_le_bytes());
            buf[o + 4] = e.kind;
            buf[o + 5] = e.flags;
            buf[o + 6..o + 8].copy_from_slice(&e.target.to_le_bytes());
            buf[o + 8..o + 16].copy_from_slice(&e.model.to_le_bytes());
            for k in 0..3 {
                buf[o + 16 + k * 4..o + 20 + k * 4].copy_from_slice(&e.pos[k].to_le_bytes());
                buf[o + 32 + k * 4..o + 36 + k * 4].copy_from_slice(&e.vel[k].to_le_bytes());
            }
            buf[o + 28..o + 32].copy_from_slice(&e.heading_deg.to_le_bytes());
            let tail = if ped_on_foot(e.kind, e.flags) { e.weapon } else { e.veh_id };
            buf[o + 44..o + 48].copy_from_slice(&tail.to_le_bytes());
        }
        out.push(buf);
    }
    out
}

/// The host clock (ms) stamped on a chunk, 0 when it has none.
pub fn chunk_time_ms(buf: &[u8]) -> u32 {
    if buf.len() >= WORLD_HDR {
        u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]])
    } else {
        0
    }
}

/// True when `buf` starts like a world chunk (cheap pre-check for the socket loop).
pub fn is_world_chunk(buf: &[u8]) -> bool {
    buf.len() >= WORLD_HDR && buf[0..4] == COOP_MAGIC && buf[4] == COOP_PROTO_VER && buf[5] == PKT_WORLD
}

/// Decodes one chunk: `(seq, entities)`. Rejects truncated / non-finite data.
pub fn decode_chunk(buf: &[u8]) -> Option<(u16, Vec<WorldEntity>)> {
    if !is_world_chunk(buf) {
        return None;
    }
    let seq = u16::from_le_bytes([buf[6], buf[7]]);
    let count = buf[10] as usize;
    if count > WORLD_PER_CHUNK || buf.len() < WORLD_HDR + count * WORLD_ENT_SIZE {
        return None;
    }
    let f = |o: usize| f32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
    let u32_at = |o: usize| u32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let o = WORLD_HDR + i * WORLD_ENT_SIZE;
        let mut model = [0u8; 8];
        model.copy_from_slice(&buf[o + 8..o + 16]);
        let (kind, flags, tail) = (buf[o + 4], buf[o + 5], u32_at(o + 44));
        let on_foot = ped_on_foot(kind, flags);
        let e = WorldEntity {
            id: u32_at(o),
            kind,
            flags,
            model: u64::from_le_bytes(model),
            pos: [f(o + 16), f(o + 20), f(o + 24)],
            heading_deg: f(o + 28),
            vel: [f(o + 32), f(o + 36), f(o + 40)],
            veh_id: if on_foot { 0 } else { tail },
            weapon: if on_foot { tail } else { 0 },
            target: u16::from_le_bytes([buf[o + 6], buf[o + 7]]),
        };
        let ok = e.id != 0
            && e.kind <= KIND_VEH
            && e.model != 0
            && e.pos.iter().all(|v| v.is_finite() && v.abs() < 100_000.0)
            && e.vel.iter().all(|v| v.is_finite() && v.abs() < 1_000.0)
            && e.heading_deg.is_finite();
        if ok {
            out.push(e);
        }
    }
    Some((seq, out))
}

// ------------------------------------------------------------------ host side

static HOST_SHARE: AtomicBool = AtomicBool::new(false);
static OUTBOX: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

pub fn host_share_enabled() -> bool {
    HOST_SHARE.load(Ordering::Relaxed)
}

pub fn set_host_share(on: bool) {
    HOST_SHARE.store(on, Ordering::Relaxed);
    if !on && let Ok(mut o) = OUTBOX.lock() {
        o.clear();
    }
}

/// Hook (game thread) hands over the newest snapshot; older unsent chunks are dropped.
pub fn set_outbox(chunks: Vec<Vec<u8>>) {
    if let Ok(mut o) = OUTBOX.try_lock() {
        *o = chunks;
    }
}

/// Socket side takes the pending chunks to send to every client.
pub fn take_outbox() -> Vec<Vec<u8>> {
    OUTBOX.try_lock().map(|mut o| std::mem::take(&mut *o)).unwrap_or_default()
}

// ---------------------------------------------------------------- client side
//
// Every entity keeps its last few states on the host's clock and is shown at the same moment as
// the host player's own copy (`COOP_INTERP_DELAY` behind the newest packet), on a smooth curve
// through its real positions. So traffic and the host's car stay where they really were relative
// to each other, even at full speed (before, traffic was pushed "to now" while the host's car was
// shown 0.13 s back: 4-6 m apart at 100 km/h).

/// Same delay as the host player's copy (`coop::COOP_INTERP_DELAY`).
const WORLD_INTERP_DELAY: f64 = 0.13;
/// Past the newest state an entity carries on at its speed this long (late / skipped snapshot).
const WORLD_MAX_EXTRAP: f64 = 0.35;

struct Track {
    snaps: VecDeque<(f64, WorldEntity)>,
    last_rx: f64,
}

struct Inbox {
    tracks: HashMap<u32, Track>,
    last_rx: f64,
    newest_t: f64,
    /// `local - host` clock offset (smallest seen = least delayed packet).
    clock_off: f64,
    /// Host time being shown and the local time it was computed at: it moves on with our frames
    /// and closes any gap to the target at most 8 % faster / slower (like the host player's copy),
    /// so a better clock estimate never makes the traffic jump.
    render_t: f64,
    render_local: f64,
}

static INBOX: Mutex<Option<Inbox>> = Mutex::new(None);
static WORLD_CLOCK0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn local_secs() -> f64 {
    WORLD_CLOCK0.get_or_init(Instant::now).elapsed().as_secs_f64()
}

fn ingest_at(ib: &mut Inbox, buf: &[u8], local: f64) {
    let Some((_, ents)) = decode_chunk(buf) else {
        return;
    };
    let sent = chunk_time_ms(buf);
    let t = if sent != 0 { f64::from(sent) / 1000.0 } else { local };
    let sample = local - t;
    let restarted = !ib.clock_off.is_finite()
        || sample - ib.clock_off > 1.5
        || (ib.newest_t.is_finite() && t < ib.newest_t - 1.0);
    if restarted {
        ib.tracks.clear();
        ib.clock_off = sample;
        ib.newest_t = f64::NAN;
        ib.render_t = f64::NAN;
    } else if sample < ib.clock_off {
        ib.clock_off = sample;
    } else {
        ib.clock_off += (sample - ib.clock_off) * 0.002;
    }
    if !(ib.newest_t >= t) {
        ib.newest_t = t;
    }
    ib.last_rx = local;
    for e in ents {
        let tr = ib.tracks.entry(e.id).or_insert_with(|| Track { snaps: VecDeque::new(), last_rx: local });
        // Another entity reusing the id (host recycled it): start over.
        if tr.snaps.back().is_some_and(|(_, b)| b.kind != e.kind || b.model != e.model) {
            tr.snaps.clear();
        }
        tr.last_rx = local;
        match tr.snaps.back_mut() {
            Some((bt, b)) if t <= *bt => {
                // Same snapshot again (or an older one): keep the newest flags only.
                if t == *bt {
                    *b = e;
                }
            }
            _ => tr.snaps.push_back((t, e)),
        }
        while tr.snaps.len() > 8 || tr.snaps.front().is_some_and(|(ft, _)| t - ft > 2.0) {
            tr.snaps.pop_front();
        }
    }
}

/// Socket side: store a received chunk (client only).
pub fn ingest(buf: &[u8]) {
    let local = local_secs();
    let Ok(mut g) = INBOX.lock() else {
        return;
    };
    let ib = g.get_or_insert_with(|| Inbox {
        tracks: HashMap::new(),
        last_rx: f64::NAN,
        newest_t: f64::NAN,
        clock_off: f64::NAN,
        render_t: f64::NAN,
        render_local: f64::NAN,
    });
    ingest_at(ib, buf, local);
}

fn ang_diff(a: f32, b: f32) -> f32 {
    (b - a + 540.0).rem_euclid(360.0) - 180.0
}

fn dist3(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// Two states close enough in time and space to draw a curve between (no teleport / respawn).
fn joined(a: &(f64, WorldEntity), b: &(f64, WorldEntity)) -> bool {
    let dt = (b.0 - a.0) as f32;
    dt > 0.0 && dt < 1.2 && dist3(a.1.pos, b.1.pos) < 90.0 * dt + 5.0
}

/// The entity at time `rt` on the host's clock: Hermite curve through its real positions and
/// headings (tangents from the neighbours, like the host player's car), with the curve's speed.
/// Before its first state / after its last it moves on at that state's speed for a short while.
fn sample_track(snaps: &VecDeque<(f64, WorldEntity)>, rt: f64) -> WorldEntity {
    let n = snaps.len();
    let vel_of = |a: &(f64, WorldEntity), b: &(f64, WorldEntity)| -> [f32; 3] {
        let d = (b.0 - a.0).max(0.001) as f32;
        [(b.1.pos[0] - a.1.pos[0]) / d, (b.1.pos[1] - a.1.pos[1]) / d, (b.1.pos[2] - a.1.pos[2]) / d]
    };
    let yaw_of = |a: &(f64, WorldEntity), b: &(f64, WorldEntity)| -> f32 {
        ang_diff(a.1.heading_deg, b.1.heading_deg) / (b.0 - a.0).max(0.001) as f32
    };
    let carry = |s: &(f64, WorldEntity), v: [f32; 3], w: f32, dt: f64| -> WorldEntity {
        let d = dt.clamp(-WORLD_MAX_EXTRAP, WORLD_MAX_EXTRAP) as f32;
        let mut e = s.1;
        e.pos = [s.1.pos[0] + v[0] * d, s.1.pos[1] + v[1] * d, s.1.pos[2] + v[2] * d];
        e.heading_deg = (s.1.heading_deg + w * d).rem_euclid(360.0);
        e.vel = if dt > WORLD_MAX_EXTRAP { [0.0; 3] } else { v };
        e
    };
    let last = &snaps[n - 1];
    if n == 1 || rt >= last.0 {
        let prev = (n >= 2 && joined(&snaps[n - 2], last)).then(|| &snaps[n - 2]);
        let (v, w) = prev.map_or((last.1.vel, 0.0), |p| (vel_of(p, last), yaw_of(p, last)));
        return carry(last, v, w, rt - last.0);
    }
    let first = &snaps[0];
    if rt <= first.0 {
        // Just appeared: show it where it was a moment before, moving, instead of parked.
        let (v, w) = if joined(first, &snaps[1]) {
            (vel_of(first, &snaps[1]), yaw_of(first, &snaps[1]))
        } else {
            (first.1.vel, 0.0)
        };
        return carry(first, v, w, rt - first.0);
    }
    let mut i = 0;
    while i + 1 < n && snaps[i + 1].0 <= rt {
        i += 1;
    }
    let a = &snaps[i];
    let b = &snaps[i + 1];
    if !joined(a, b) {
        return if rt - a.0 < b.0 - rt { carry(a, [0.0; 3], 0.0, 0.0) } else { carry(b, [0.0; 3], 0.0, 0.0) };
    }
    let dt = (b.0 - a.0).max(0.001);
    let u = ((rt - a.0) / dt).clamp(0.0, 1.0) as f32;
    let dtf = dt as f32;
    let before = (i > 0 && joined(&snaps[i - 1], a)).then(|| &snaps[i - 1]);
    let after = (i + 2 < n && joined(b, &snaps[i + 2])).then(|| &snaps[i + 2]);
    let ma = before.map_or_else(|| vel_of(a, b), |p| vel_of(p, b));
    let mb = after.map_or_else(|| vel_of(a, b), |q| vel_of(a, q));
    let (u2, u3) = (u * u, u * u * u);
    let (h00, h10, h01, h11) = (2.0 * u3 - 3.0 * u2 + 1.0, u3 - 2.0 * u2 + u, -2.0 * u3 + 3.0 * u2, u3 - u2);
    let (d00, d10, d01, d11) = (6.0 * u2 - 6.0 * u, 3.0 * u2 - 4.0 * u + 1.0, -6.0 * u2 + 6.0 * u, 3.0 * u2 - 2.0 * u);
    let mut e = b.1;
    for k in 0..3 {
        e.pos[k] = h00 * a.1.pos[k] + h10 * dtf * ma[k] + h01 * b.1.pos[k] + h11 * dtf * mb[k];
        e.vel[k] = (d00 * a.1.pos[k] + d10 * dtf * ma[k] + d01 * b.1.pos[k] + d11 * dtf * mb[k]) / dtf;
    }
    let ha = a.1.heading_deg;
    let hb = ha + ang_diff(ha, b.1.heading_deg);
    let wa = before.map_or_else(|| yaw_of(a, b), |q| ang_diff(q.1.heading_deg, b.1.heading_deg) / (b.0 - q.0).max(0.001) as f32);
    let wb = after.map_or_else(|| yaw_of(a, b), |q| ang_diff(ha, q.1.heading_deg) / (q.0 - a.0).max(0.001) as f32);
    e.heading_deg = (h00 * ha + h10 * dtf * wa + h01 * hb + h11 * dtf * wb).rem_euclid(360.0);
    e
}

fn snapshot_at(ib: &mut Inbox, local: f64, max_age: f32) -> Vec<(WorldEntity, f32)> {
    ib.tracks
        .retain(|_, tr| (local - tr.last_rx) < f64::from(max_age) && !tr.snaps.is_empty());
    let target = local - ib.clock_off - WORLD_INTERP_DELAY;
    let step = (local - ib.render_local).clamp(0.0, 0.5);
    let rt = if !ib.render_t.is_finite() || (target - (ib.render_t + step)).abs() > 0.5 {
        target
    } else {
        ib.render_t + step + (target - (ib.render_t + step)).clamp(-0.08 * step, 0.08 * step)
    };
    ib.render_t = rt;
    ib.render_local = local;
    ib.tracks
        .values()
        .map(|tr| (sample_track(&tr.snaps, rt), (local - tr.last_rx) as f32))
        .collect()
}

/// Hook side: every entity seen in the last `max_age` seconds, placed where it was at the moment
/// the host player's copy is shown (pos / heading / velocity already on the smooth curve), with
/// the seconds since it was last received. `None` when the host has not sent world data for 3 s.
pub fn client_snapshot(max_age: f32) -> Option<Vec<(WorldEntity, f32)>> {
    let local = local_secs();
    let mut g = INBOX.try_lock().ok()?;
    let ib = g.as_mut()?;
    if !(local - ib.last_rx < 3.0) {
        ib.tracks.clear();
        return None;
    }
    Some(snapshot_at(ib, local, max_age))
}

// ------------------------------------------------------------------ events

/// Client: events still to send, each with how many more times (UDP may lose one).
static EVT_OUT: Mutex<Vec<(WorldEvent, u8)>> = Mutex::new(Vec::new());
/// Host: events received, not yet applied.
static EVT_IN: Mutex<Vec<WorldEvent>> = Mutex::new(Vec::new());

/// Client (game side): tell the host about something done to one of its NPCs.
pub fn queue_event(ev: WorldEvent) {
    if let Ok(mut q) = EVT_OUT.lock()
        && q.len() < 64
    {
        q.retain(|(e, _)| !(e.kind == ev.kind && e.id == ev.id));
        q.push((ev, 3));
    }
}

/// Client (socket side): the packet to send now (each event goes out 3 times, on 3 network
/// steps), or `None` when there is nothing.
pub fn take_event_packet(peer_id: u32) -> Option<Vec<u8>> {
    let mut q = EVT_OUT.try_lock().ok()?;
    if q.is_empty() {
        return None;
    }
    let evs: Vec<WorldEvent> = q.iter().take(EVT_MAX).map(|(e, _)| *e).collect();
    for (_, left) in q.iter_mut().take(EVT_MAX) {
        *left = left.saturating_sub(1);
    }
    q.retain(|(_, left)| *left > 0);
    Some(encode_events(peer_id, &evs))
}

/// Host (socket side): store a received event packet.
pub fn ingest_events(buf: &[u8]) {
    let Some((_, evs)) = decode_events(buf) else {
        return;
    };
    if let Ok(mut q) = EVT_IN.lock() {
        for e in evs {
            if q.len() < 128 && !q.iter().any(|x| x.kind == e.kind && x.id == e.id) {
                q.push(e);
            }
        }
    }
}

/// Host (game side): events to apply now.
pub fn take_events() -> Vec<WorldEvent> {
    EVT_IN.try_lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
}

/// Lobby left / mode changed: forget everything in both boxes.
pub fn clear() {
    if let Ok(mut g) = INBOX.lock() {
        *g = None;
    }
    if let Ok(mut o) = OUTBOX.lock() {
        o.clear();
    }
    if let Ok(mut q) = EVT_OUT.lock() {
        q.clear();
    }
    if let Ok(mut q) = EVT_IN.lock() {
        q.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ent(id: u32) -> WorldEntity {
        WorldEntity {
            id,
            kind: (id % 2) as u8,
            flags: WF_IN_VEH | WF_DRIVER,
            model: 0x1234_5678_9abc_def0 ^ u64::from(id),
            pos: [id as f32, -2.5, 30.25],
            heading_deg: 91.5,
            vel: [1.0, -3.0, 0.5],
            veh_id: id + 7,
            weapon: 0,
            target: 0,
        }
    }

    #[test]
    fn a_shooting_npc_says_its_gun_and_whom() {
        let cop = WorldEntity {
            id: 5,
            kind: KIND_PED,
            flags: WF_FIRING,
            model: 99,
            pos: [1.0, 2.0, 3.0],
            weapon: 0x1b06_d571,
            target: player_code(0xABCD_0000),
            ..Default::default()
        };
        assert_eq!(cop.target, 1, "a peer id ending in 0000 is still somebody");
        let mut in_car = cop;
        in_car.flags = WF_IN_VEH | WF_DRIVER;
        in_car.weapon = 0;
        in_car.veh_id = 42;
        let car = WorldEntity { id: 42, kind: KIND_VEH, model: 7, ..Default::default() };
        let chunks = encode_snapshot(1, 0, &[cop, in_car, car]);
        let (_, back) = decode_chunk(&chunks[0]).expect("decode");
        assert_eq!(back, vec![cop, in_car, car]);
        // What an older host sends for a ped on foot (zeros there): no gun, nobody.
        let mut old = chunks[0].clone();
        old[WORLD_HDR + 6..WORLD_HDR + 8].fill(0);
        old[WORLD_HDR + 44..WORLD_HDR + 48].fill(0);
        let (_, back) = decode_chunk(&old).expect("decode old");
        assert_eq!((back[0].weapon, back[0].target, back[0].veh_id), (0, 0, 0));
    }

    #[test]
    fn world_roundtrip_and_chunking() {
        let ents: Vec<WorldEntity> = (1..=50).map(ent).collect();
        let chunks = encode_snapshot(77, 4321, &ents);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.len() <= WORLD_MAX_CHUNK));
        let mut back = Vec::new();
        for c in &chunks {
            let (seq, mut e) = decode_chunk(c).expect("decode");
            assert_eq!(seq, 77);
            assert_eq!(chunk_time_ms(c), 4321);
            back.append(&mut e);
        }
        assert_eq!(back, ents);
    }

    #[test]
    fn world_events_roundtrip_and_resend() {
        let evs = [
            WorldEvent { kind: EVT_KILL, id: 12, value: 0.0 },
            WorldEvent { kind: EVT_HURT, id: 99, value: 35.5 },
        ];
        let b = encode_events(7, &evs);
        assert!(is_world_event(&b) && !is_world_chunk(&b));
        assert_eq!(decode_events(&b), Some((7, evs.to_vec())));
        assert!(decode_events(&b[..b.len() - 1]).is_none());
        let mut bad = b.clone();
        bad[EVT_HDR + 8..EVT_HDR + 12].copy_from_slice(&f32::NAN.to_le_bytes());
        assert_eq!(decode_events(&bad).map(|(_, e)| e.len()), Some(1));
        // Each queued event is sent on three steps, then dropped.
        let _guard = crate::TEST_INPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        queue_event(evs[0]);
        for _ in 0..3 {
            let p = take_event_packet(7).expect("packet");
            assert_eq!(decode_events(&p).map(|(_, e)| e), Some(vec![evs[0]]));
        }
        assert!(take_event_packet(7).is_none());
        // The host gets each event once even when it arrives three times.
        for _ in 0..3 {
            ingest_events(&b);
        }
        assert_eq!(take_events(), evs.to_vec());
        assert!(take_events().is_empty());
    }

    fn new_inbox() -> Inbox {
        Inbox {
            tracks: HashMap::new(),
            last_rx: f64::NAN,
            newest_t: f64::NAN,
            clock_off: f64::NAN,
            render_t: f64::NAN,
            render_local: f64::NAN,
        }
    }

    /// A car doing 45 m/s (162 km/h) into a bend, sent at 12 Hz with network jitter and one lost
    /// snapshot: what the client shows stays on the real path, moves steadily (no jumps), and is
    /// at the same moment as the host player's copy (0.13 s back).
    #[test]
    fn fast_car_stays_on_its_path_and_in_time() {
        let path = |t: f64| -> ([f32; 3], f32) {
            let v = 45.0f64;
            if t < 2.0 {
                ([0.0, (v * t) as f32, 10.0], 0.0)
            } else {
                let a = v * (t - 2.0) / 120.0;
                let x = -120.0 + 120.0 * a.cos();
                let y = v * 2.0 + 120.0 * a.sin();
                ([x as f32, y as f32, 10.0], a.to_degrees() as f32)
            }
        };
        let mut ib = new_inbox();
        let latency = 0.06;
        let mut rng = 7u32;
        let mut shown: Vec<(f64, [f32; 3])> = Vec::new();
        let mut host_t = 0.0f64;
        let mut next_send = 0.0f64;
        let mut sent = 0u32;
        // Packets in flight: (arrival local time, chunk).
        let mut flight: Vec<(f64, Vec<u8>)> = Vec::new();
        while host_t < 5.0 {
            let local = 100.0 + host_t;
            if host_t >= next_send {
                next_send += 1.0 / 12.0;
                sent += 1;
                if sent != 20 {
                    let (pos, hdg) = path(host_t);
                    let e = WorldEntity { id: 9, kind: KIND_VEH, model: 77, pos, heading_deg: hdg, ..Default::default() };
                    rng = rng.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    let jitter = f64::from((rng >> 16) % 30) / 1000.0;
                    let c = encode_snapshot(sent as u16, (host_t * 1000.0) as u32 + 1, &[e]);
                    flight.push((local + latency + jitter, c[0].clone()));
                }
            }
            flight.sort_by(|a, b| a.0.total_cmp(&b.0));
            while flight.first().is_some_and(|f| f.0 <= local) {
                let (_, c) = flight.remove(0);
                ingest_at(&mut ib, &c, local);
            }
            if host_t > 0.6 {
                let snap = snapshot_at(&mut ib, local, 1.5);
                assert_eq!(snap.len(), 1);
                shown.push((host_t, snap[0].0.pos));
            }
            host_t += 1.0 / 60.0;
        }
        let mut worst_path = 0.0f32;
        let mut worst_step = 0.0f32;
        for w in shown.windows(2) {
            // One frame is 1/60 s: at 45 m/s that is 0.75 m. Never jump much more than that.
            worst_step = worst_step.max(dist3(w[0].1, w[1].1));
        }
        for (t, p) in &shown {
            // Shown 0.13 s (+ the fastest packet's trip) behind the host's present.
            let (want, _) = path(*t - 0.13 - latency);
            worst_path = worst_path.max(dist3(*p, want));
        }
        eprintln!("coche rapido: paso max {worst_step:.3} m, error max {worst_path:.3} m");
        assert!(worst_step < 1.0, "step {worst_step}");
        assert!(worst_path < 1.5, "path error {worst_path}");
    }

    #[test]
    fn new_entity_starts_moving_and_old_hosts_still_work() {
        let mut ib = new_inbox();
        let e = WorldEntity { id: 4, kind: KIND_VEH, model: 5, pos: [0.0, 0.0, 0.0], vel: [0.0, 30.0, 0.0], ..Default::default() };
        // No host clock (older host): receive time is used.
        let c = encode_snapshot(1, 0, &[e]);
        ingest_at(&mut ib, &c[0], 10.0);
        let s = snapshot_at(&mut ib, 10.0, 1.5);
        // Shown 0.13 s before its first state, already moving at its speed.
        assert!((s[0].0.pos[1] + 3.9).abs() < 0.01, "{:?}", s[0].0.pos);
        assert!((s[0].0.vel[1] - 30.0).abs() < 0.01);
        // Gone after max_age without updates.
        assert!(snapshot_at(&mut ib, 12.0, 1.5).is_empty());
    }

    #[test]
    fn world_rejects_bad_chunks() {
        let chunks = encode_snapshot(1, 0, &[ent(3)]);
        let mut c = chunks[0].clone();
        assert!(decode_chunk(&c[..20]).is_none());
        c[WORLD_HDR + 16..WORLD_HDR + 20].copy_from_slice(&f32::NAN.to_le_bytes());
        assert_eq!(decode_chunk(&c).map(|(_, e)| e.len()), Some(0));
        let mut d = chunks[0].clone();
        d[5] = 2;
        assert!(decode_chunk(&d).is_none());
    }
}
