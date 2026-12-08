//! Co-op: things a player drops on the ground (a bag with what is inside, a weapon, a drink...).
//!
//! Every player sends, twice a second, the list of what it dropped that still lies there, plus the
//! list of the other players' things it picked up ("claims"). The others show a copy of each
//! dropped thing at the same spot and can pick it up (E): they get the same items, and the owner
//! sees its original disappear. Whole lists instead of one-off events, so a lost packet changes
//! nothing: the next one carries the same state.
//!
//! This module holds the wire format and the shared boxes; `hook.rs` does the game side
//! (spotting drops, making the copies, picking up) and `coop.rs` the sockets.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crate::coop::{COOP_MAGIC, COOP_PROTO_VER};

/// 8: the whole list of ids in every packet and the details of a few of them (EzsMenu 23+). The
/// old 7 (EzsMenu 20-22, at most 9 things) and 6 are ignored, so two different versions never
/// misread each other's things.
pub const PKT_ITEMS: u8 = 8;
/// `MYCP`, ver, kind, id count, claim count, sender peer id, sequence, details count, 3 spare.
const HDR: usize = 20;
const ITEM_FIXED: usize = 49;
const CONTENT_SIZE: usize = 8;
const CLAIM_SIZE: usize = 8;
const ID_SIZE: usize = 4;
/// Most things one player has on the ground (all their ids go in every packet).
pub const MAX_ITEMS: usize = 32;
/// Details (model, spot, contents) per packet: new or changed things first, then the others in
/// turn, so a packet always fits and every thing is sent again every few seconds.
pub const PAGE_ITEMS: usize = 6;
pub const MAX_CONTENTS: usize = 8;
pub const MAX_CLAIMS: usize = 16;
/// In a thing's contents, the quantity carries what kind of thing it is in its top bits:
/// a weapon (given as a weapon, with its ammo next to it)...
pub const QTY_WEAPON: u32 = 1 << 31;
/// ...or cash (the low bits are dollars)...
pub const QTY_CASH: u32 = 1 << 30;
/// ...and the low 30 bits are how many (or how much).
pub const QTY_MASK: u32 = QTY_CASH - 1;
/// Fake peer of the solo test ("eco"): our own drops come back from it.
pub const ECHO_PEER: u32 = 0x0EC0_0EC0;
/// Where the solo test shows its copies relative to the original (metres, +X): on the very spot,
/// with our original hidden, so we see exactly what the friend sees.
pub const ECHO_SHIFT: f32 = 0.0;
/// A player we have not heard from for this long has no things on the ground any more (long, so
/// a bad patch of the connection or a loading screen never makes them vanish).
const REMOTE_TIMEOUT: Duration = Duration::from_secs(30);
/// A claim is sent at least this long, and after that until the owner's list no longer has the
/// thing (it removed it), or it stops answering for `CLAIM_MAX`. A claim that ran out while the
/// owner still showed the thing would bring its copy back to be picked up a second time.
const CLAIM_MIN: Duration = Duration::from_secs(3);
const CLAIM_MAX: Duration = Duration::from_secs(600);
/// After this long without a packet from a player, the next one is taken whatever its number.
const SEQ_RESET: Duration = Duration::from_secs(3);
const SEND_EVERY: Duration = Duration::from_millis(500);
/// How long something must stay gone from the inventory before it counts as dropped.
pub const SETTLE: Duration = Duration::from_millis(300);
/// Most anyone gets from one thing on the ground: dollars, and how many of an item.
pub const MAX_CASH: u32 = 10_000_000;
pub const MAX_COUNT: u32 = 100_000;

/// One dropped thing: what it looks like, where it lies and what you get when you pick it up.
#[derive(Clone, Debug, PartialEq)]
pub struct GroundItem {
    /// Unique among the owner's things.
    pub id: u32,
    /// Object model (64-bit hash, as the object pool stores it).
    pub model: u64,
    pub pos: [f32; 3],
    /// Which way it lies: forward and up axes (a gun on its side, a bag tipped over...).
    pub fwd: [f32; 3],
    pub up: [f32; 3],
    /// `(inventory item hash, quantity | kind bits)`: what left the owner when it was dropped
    /// (see `QTY_WEAPON`, `QTY_CASH`, `QTY_MASK`).
    pub contents: Vec<(u32, u32)>,
}

/// "I picked up thing `id` of player `owner`".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Claim {
    pub owner: u32,
    pub id: u32,
}

/// One items packet: everything the sender has on the ground (`ids`), the details of some of
/// them (`items`), and what it picked up of the others' (`claims`).
#[derive(Clone, Debug, PartialEq)]
pub struct ItemsPacket {
    pub peer: u32,
    pub seq: u32,
    pub ids: Vec<u32>,
    pub items: Vec<GroundItem>,
    pub claims: Vec<Claim>,
}

pub fn encode(peer_id: u32, seq: u32, ids: &[u32], items: &[GroundItem], claims: &[Claim]) -> Vec<u8> {
    let ids = &ids[..ids.len().min(MAX_ITEMS)];
    let items = &items[..items.len().min(PAGE_ITEMS)];
    let claims = &claims[..claims.len().min(MAX_CLAIMS)];
    let mut b = Vec::with_capacity(
        HDR + claims.len() * CLAIM_SIZE + ids.len() * ID_SIZE + items.len() * (ITEM_FIXED + 24),
    );
    b.extend_from_slice(&COOP_MAGIC);
    b.push(COOP_PROTO_VER);
    b.push(PKT_ITEMS);
    b.push(ids.len() as u8);
    b.push(claims.len() as u8);
    b.extend_from_slice(&peer_id.to_le_bytes());
    b.extend_from_slice(&seq.to_le_bytes());
    b.push(items.len() as u8);
    b.extend_from_slice(&[0, 0, 0]);
    for c in claims {
        b.extend_from_slice(&c.owner.to_le_bytes());
        b.extend_from_slice(&c.id.to_le_bytes());
    }
    for id in ids {
        b.extend_from_slice(&id.to_le_bytes());
    }
    for it in items {
        b.extend_from_slice(&it.id.to_le_bytes());
        b.extend_from_slice(&it.model.to_le_bytes());
        for v in it.pos {
            b.extend_from_slice(&v.to_le_bytes());
        }
        for v in it.fwd.iter().chain(it.up.iter()) {
            b.extend_from_slice(&v.to_le_bytes());
        }
        let n = it.contents.len().min(MAX_CONTENTS);
        b.push(n as u8);
        for &(h, q) in &it.contents[..n] {
            b.extend_from_slice(&h.to_le_bytes());
            b.extend_from_slice(&q.to_le_bytes());
        }
    }
    b
}

pub fn is_items_packet(buf: &[u8]) -> bool {
    buf.len() >= HDR && buf[0..4] == COOP_MAGIC && buf[4] == COOP_PROTO_VER && buf[5] == PKT_ITEMS
}

/// The packet, or `None` for anything malformed.
pub fn decode(buf: &[u8]) -> Option<ItemsPacket> {
    if !is_items_packet(buf) {
        return None;
    }
    let n_ids = usize::from(buf[6]);
    let n_claims = usize::from(buf[7]);
    let n_items = usize::from(buf[16]);
    if n_ids > MAX_ITEMS || n_claims > MAX_CLAIMS || n_items > PAGE_ITEMS || n_items > n_ids {
        return None;
    }
    let u32_at = |o: usize| buf.get(o..o + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]));
    let f32_at = |o: usize| u32_at(o).map(f32::from_bits);
    let peer = u32_at(8)?;
    let seq = u32_at(12)?;
    let mut o = HDR;
    let mut claims = Vec::with_capacity(n_claims);
    for _ in 0..n_claims {
        claims.push(Claim { owner: u32_at(o)?, id: u32_at(o + 4)? });
        o += CLAIM_SIZE;
    }
    let mut ids = Vec::with_capacity(n_ids);
    for _ in 0..n_ids {
        let id = u32_at(o)?;
        if id != 0 && !ids.contains(&id) {
            ids.push(id);
        }
        o += ID_SIZE;
    }
    let mut items = Vec::with_capacity(n_items);
    for _ in 0..n_items {
        let id = u32_at(o)?;
        let model = u64::from(u32_at(o + 4)?) | (u64::from(u32_at(o + 8)?) << 32);
        let pos = [f32_at(o + 12)?, f32_at(o + 16)?, f32_at(o + 20)?];
        let fwd = [f32_at(o + 24)?, f32_at(o + 28)?, f32_at(o + 32)?];
        let up = [f32_at(o + 36)?, f32_at(o + 40)?, f32_at(o + 44)?];
        let n = usize::from(*buf.get(o + 48)?);
        if n > MAX_CONTENTS {
            return None;
        }
        o += ITEM_FIXED;
        let mut contents = Vec::with_capacity(n);
        for _ in 0..n {
            let h = u32_at(o)?;
            let q = u32_at(o + 4)?;
            if let Some(q) = sane_quantity(h, q) {
                contents.push((h, q));
            }
            o += CONTENT_SIZE;
        }
        let sane = ids.contains(&id)
            && model != 0
            && pos.iter().all(|v| v.is_finite() && v.abs() < 80_000.0)
            && fwd.iter().chain(up.iter()).all(|v| v.is_finite() && v.abs() <= 1.5);
        if sane {
            items.push(GroundItem { id, model, pos, fwd, up, contents });
        }
    }
    Some(ItemsPacket { peer, seq, ids, items, claims })
}

/// A received content's quantity, or `None` if it makes no sense (never give a billion of
/// anything because of a broken or foreign packet).
fn sane_quantity(h: u32, q: u32) -> Option<u32> {
    let n = q & QTY_MASK;
    if h == 0 || n == 0 {
        return None;
    }
    match q & !QTY_MASK {
        QTY_WEAPON => Some(QTY_WEAPON | 1),
        QTY_CASH => (n <= MAX_CASH).then_some(q),
        0 => (n <= MAX_COUNT).then_some(q),
        _ => None,
    }
}

/// Takes out of `lost` what was spent rather than dropped, and returns it (for the log):
/// - items that went while the gun's clip changed (`clip_changed`: shooting or reloading uses
///   ammo), unless a weapon left too then (a gun dropped with its ammo);
/// - money that went while something came in (`gained`: a purchase).
pub fn drop_spent(
    lost: &mut Vec<(u32, u32, Instant)>,
    clip_changed: Option<Instant>,
    gained: Option<Instant>,
) -> Vec<(u32, u32)> {
    let gap = |a: Instant, b: Instant| if a > b { a.duration_since(b) } else { b.duration_since(a) };
    let near = |a: Option<Instant>, b: Instant, ms: u64| a.is_some_and(|a| gap(a, b) <= Duration::from_millis(ms));
    let weapon_at: Vec<Instant> = lost.iter().filter(|l| l.1 & QTY_WEAPON != 0).map(|l| l.2).collect();
    let mut out = Vec::new();
    lost.retain(|&(h, q, lt)| {
        let spent = if q & QTY_WEAPON != 0 {
            false
        } else if q & QTY_CASH != 0 {
            near(gained, lt, 2500)
        } else {
            near(clip_changed, lt, 1500) && !weapon_at.iter().any(|&w| gap(w, lt) <= Duration::from_millis(1500))
        };
        if spent {
            out.push((h, q));
        }
        !spent
    });
    out
}

/// Pairs an object that just appeared on the ground (at `t`) with what left the player around
/// then (`lost`: `(hash, quantity | kind bits, when)`), and takes those out of `lost`.
///
/// A gun that left the player's hands takes one weapon (and the items that left within 1.2 s:
/// its ammo); anything else takes the items and money that left within 2.5 s, never a weapon. So a
/// bag and a gun dropped one after the other each get their own. `None` if nothing fits.
///
/// Only losses seen for `SETTLE` by `now` count: a one-off misread of the inventory (it comes
/// back at the next look) must never be shared as a drop.
pub fn take_contents(
    lost: &mut Vec<(u32, u32, Instant)>,
    t: Instant,
    is_gun: bool,
    now: Instant,
) -> Option<Vec<(u32, u32)>> {
    let gap = |lt: Instant| if lt > t { lt.duration_since(t) } else { t.duration_since(lt) };
    let settled = |lt: Instant| now.checked_duration_since(lt).is_some_and(|d| d >= SETTLE);
    let window = |lt: Instant| gap(lt) <= Duration::from_millis(2500) && settled(lt);
    let close = |lt: Instant| gap(lt) <= Duration::from_millis(1200);
    let is_weapon = |q: u32| q & QTY_WEAPON != 0;
    if !lost.iter().any(|&(_, q, lt)| window(lt) && is_weapon(q) == is_gun) {
        return None;
    }
    let mut contents: Vec<(u32, u32)> = Vec::new();
    let mut took_gun = false;
    lost.retain(|&(h, q, lt)| {
        if !window(lt) {
            return true;
        }
        let gun = is_weapon(q);
        if is_gun {
            if gun {
                if took_gun {
                    return true;
                }
                took_gun = true;
            } else if !close(lt) {
                return true;
            }
        } else if gun {
            return true;
        }
        let kind = q & !QTY_MASK;
        let room = contents.len() < MAX_CONTENTS;
        match contents.iter_mut().find(|(ch, cq)| *ch == h && cq & !QTY_MASK == kind) {
            Some(e) if !gun => e.1 = kind | ((e.1 & QTY_MASK) + (q & QTY_MASK)).min(QTY_MASK),
            Some(_) => {}
            None if room => contents.push((h, q)),
            None => return true,
        }
        false
    });
    Some(contents)
}

// ---------------------------------------------------------------- shared state

struct Local {
    items: Vec<GroundItem>,
    /// Ids of things new or changed since their details last went out: they go first.
    queue: Vec<u32>,
    /// Where the round of the other things' details goes on.
    cursor: usize,
    claims: Vec<(Claim, Instant)>,
    seq: u32,
    last_tx: Option<Instant>,
    dirty: bool,
}

struct Remote {
    /// Everything that player has on the ground (its last list)...
    ids: Vec<u32>,
    /// ...and the details we got of them (a thing shows once its details came).
    items: HashMap<u32, GroundItem>,
    claims: Vec<Claim>,
    last_rx: Instant,
    seq: u32,
}

static LOCAL: Mutex<Local> = Mutex::new(Local {
    items: Vec::new(),
    queue: Vec::new(),
    cursor: 0,
    claims: Vec::new(),
    seq: 0,
    last_tx: None,
    dirty: false,
});
static REMOTE: Mutex<Option<HashMap<u32, Remote>>> = Mutex::new(None);
static LOCAL_ID: AtomicU32 = AtomicU32::new(0);
static ECHO: AtomicBool = AtomicBool::new(false);
static TOASTS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
/// Players that just left: a late packet of theirs must not bring their things back.
static GONE: Mutex<Vec<(u32, Instant)>> = Mutex::new(Vec::new());
const GONE_FOR: Duration = Duration::from_secs(5);

/// Solo test: our own drops come back as if another player had dropped them (our original is
/// hidden meanwhile, so the copy is what we see, like the friend).
pub fn echo_enabled() -> bool {
    ECHO.load(Ordering::Relaxed)
}

pub fn set_echo(on: bool) {
    ECHO.store(on, Ordering::Relaxed);
    if !on && let Ok(mut g) = REMOTE.lock() {
        if let Some(m) = g.as_mut() {
            m.remove(&ECHO_PEER);
        }
    }
}

/// Game side: what we dropped and still lies there.
pub fn set_my_items(items: Vec<GroundItem>) {
    if let Ok(mut l) = LOCAL.lock() {
        if l.items != items {
            for it in &items {
                if !l.items.contains(it) && !l.queue.contains(&it.id) {
                    l.queue.push(it.id);
                }
            }
            l.items = items;
            l.dirty = true;
        }
    }
}

/// Game side: we picked up `owner`'s thing `id`.
pub fn add_claim(owner: u32, id: u32) {
    if let Ok(mut l) = LOCAL.lock() {
        let c = Claim { owner, id };
        if !l.claims.iter().any(|(x, _)| *x == c) {
            l.claims.push((c, Instant::now()));
            if l.claims.len() > MAX_CLAIMS {
                l.claims.remove(0);
            }
        }
        l.dirty = true;
    }
}

/// Things we picked up (so their copies are not made again while the owner catches up).
pub fn my_claims() -> Vec<Claim> {
    LOCAL.lock().map(|l| l.claims.iter().map(|(c, _)| *c).collect()).unwrap_or_default()
}

/// Ids of OUR things somebody picked up: the game side removes the originals.
pub fn claims_on_me() -> Vec<u32> {
    let me = LOCAL_ID.load(Ordering::Relaxed);
    let mut out = Vec::new();
    if let Ok(g) = REMOTE.lock()
        && let Some(m) = g.as_ref()
    {
        for r in m.values() {
            for c in &r.claims {
                if me != 0 && c.owner == me && !out.contains(&c.id) {
                    out.push(c.id);
                }
            }
        }
    }
    // Solo test: picking up the echo's copy is picking up our own thing.
    if echo_enabled() {
        for c in my_claims() {
            if c.owner == ECHO_PEER && !out.contains(&c.id) {
                out.push(c.id);
            }
        }
    }
    out
}

/// Everybody else's things on the ground: `(owner peer id, thing)`.
pub fn remote_items() -> Vec<(u32, GroundItem)> {
    let now = Instant::now();
    let Ok(mut g) = REMOTE.lock() else {
        return Vec::new();
    };
    let Some(m) = g.as_mut() else {
        return Vec::new();
    };
    m.retain(|_, r| now.duration_since(r.last_rx) < REMOTE_TIMEOUT);
    let mut out = Vec::new();
    for (&owner, r) in m.iter() {
        for id in &r.ids {
            if let Some(it) = r.items.get(id) {
                out.push((owner, it.clone()));
            }
        }
    }
    out.sort_by_key(|(o, it)| (*o, it.id));
    out
}

/// A player left the session: its things are gone at once (the long `REMOTE_TIMEOUT` is only for
/// a bad connection, when it is still playing).
pub fn forget_peer(peer: u32) {
    if let Ok(mut g) = GONE.lock() {
        let now = Instant::now();
        g.retain(|(p, t)| *p != peer && now.duration_since(*t) < GONE_FOR);
        g.push((peer, now));
    }
    if let Ok(mut g) = REMOTE.lock()
        && let Some(m) = g.as_mut()
    {
        m.remove(&peer);
    }
}

/// `seq` is newer than `last` (wrapping).
fn seq_newer(seq: u32, last: u32) -> bool {
    (seq.wrapping_sub(last) as i32) > 0
}

fn ingest_from(p: ItemsPacket) {
    if GONE
        .lock()
        .is_ok_and(|g| g.iter().any(|(peer, t)| *peer == p.peer && t.elapsed() < GONE_FOR))
    {
        return;
    }
    if let Ok(mut g) = REMOTE.lock() {
        let m = g.get_or_insert_with(HashMap::new);
        let now = Instant::now();
        if let Some(r) = m.get(&p.peer) {
            // An older list that arrived late (UDP can swap them) would bring back, for a moment,
            // a thing already picked up.
            if p.peer != ECHO_PEER && !seq_newer(p.seq, r.seq) && now.duration_since(r.last_rx) < SEQ_RESET {
                return;
            }
        } else if m.len() > 32 {
            return;
        }
        let r = m.entry(p.peer).or_insert_with(|| Remote {
            ids: Vec::new(),
            items: HashMap::new(),
            claims: Vec::new(),
            last_rx: now,
            seq: p.seq,
        });
        r.ids = p.ids;
        r.claims = p.claims;
        r.last_rx = now;
        r.seq = p.seq;
        for it in p.items {
            if r.ids.contains(&it.id) {
                r.items.insert(it.id, it);
            }
        }
        let ids = &r.ids;
        r.items.retain(|id, _| ids.contains(id));
    }
}

/// Socket side: a received items packet (any mode; the host also passes it on to the others).
pub fn ingest(buf: &[u8]) {
    let Some(p) = decode(buf) else {
        return;
    };
    let me = LOCAL_ID.load(Ordering::Relaxed);
    if p.peer == 0 || (me != 0 && p.peer == me) || p.peer == ECHO_PEER {
        return;
    }
    ingest_from(p);
}

/// Socket side: the packet to send now (twice a second, or at once after a change).
pub fn take_packet(local_peer_id: u32) -> Option<Vec<u8>> {
    LOCAL_ID.store(local_peer_id, Ordering::Relaxed);
    let now = Instant::now();
    // What each owner still has on the ground (to know which claims it has acted on).
    let listed: HashMap<u32, Vec<u32>> = REMOTE
        .lock()
        .ok()
        .and_then(|g| {
            g.as_ref().map(|m| {
                m.iter()
                    .filter(|(_, r)| now.duration_since(r.last_rx) < REMOTE_TIMEOUT)
                    .map(|(&o, r)| (o, r.ids.clone()))
                    .collect()
            })
        })
        .unwrap_or_default();
    let Ok(mut l) = LOCAL.lock() else {
        return None;
    };
    l.claims.retain(|(c, t)| {
        let age = now.duration_since(*t);
        age < CLAIM_MIN || (age < CLAIM_MAX && listed.get(&c.owner).is_none_or(|ids| ids.contains(&c.id)))
    });
    let due = l.dirty || !l.queue.is_empty() || l.last_tx.is_none_or(|t| now.duration_since(t) >= SEND_EVERY);
    if !due {
        return None;
    }
    l.dirty = false;
    l.last_tx = Some(now);
    l.seq = l.seq.wrapping_add(1);
    let n = l.items.len().min(MAX_ITEMS);
    let ids: Vec<u32> = l.items[..n].iter().map(|it| it.id).collect();
    // Details: new / changed things first, then the others in turn.
    let mut page: Vec<GroundItem> = Vec::new();
    let mut queue = std::mem::take(&mut l.queue);
    queue.retain(|id| ids.contains(id));
    while page.len() < PAGE_ITEMS && !queue.is_empty() {
        let id = queue.remove(0);
        if let Some(it) = l.items[..n].iter().find(|it| it.id == id) {
            page.push(it.clone());
        }
    }
    l.queue = queue;
    let mut looked = 0;
    while page.len() < PAGE_ITEMS && looked < n {
        let i = l.cursor % n;
        l.cursor = (i + 1) % n;
        looked += 1;
        if !page.iter().any(|p| p.id == l.items[i].id) {
            page.push(l.items[i].clone());
        }
    }
    let claims: Vec<Claim> = l.claims.iter().map(|(c, _)| *c).collect();
    let bytes = encode(local_peer_id, l.seq, &ids, &page, &claims);
    drop(l);
    // The echo's copies come through the same wire format as a real player's.
    if echo_enabled() {
        for it in &mut page {
            it.pos[0] += ECHO_SHIFT;
        }
        let wire = encode(ECHO_PEER, 0, &ids, &page, &[]);
        if let Some(p) = decode(&wire) {
            ingest_from(p);
        }
    }
    Some(bytes)
}

/// Session over: forget everybody's things (the game side removes the copies). The solo test
/// ends with it (the next session does not start with it on unnoticed).
pub fn clear() {
    ECHO.store(false, Ordering::Relaxed);
    if let Ok(mut g) = GONE.lock() {
        g.clear();
    }
    if let Ok(mut g) = REMOTE.lock() {
        *g = None;
    }
    if let Ok(mut l) = LOCAL.lock() {
        l.items.clear();
        l.queue.clear();
        l.cursor = 0;
        l.claims.clear();
        l.dirty = false;
        l.last_tx = None;
    }
}

/// Game side: a notice for the player (menu toast).
pub fn push_toast(title: &str, body: &str) {
    if let Ok(mut t) = TOASTS.lock()
        && t.len() < 8
    {
        t.push((title.to_owned(), body.to_owned()));
    }
}

pub fn drain_toasts() -> Vec<(String, String)> {
    TOASTS.lock().map(|mut t| std::mem::take(&mut *t)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tests that use the shared boxes run one at a time.
    static SHARED: Mutex<()> = Mutex::new(());

    /// A packet with every thing in full (as long as they fit in one page).
    fn wire(peer: u32, seq: u32, items: &[GroundItem], claims: &[Claim]) -> Vec<u8> {
        let ids: Vec<u32> = items.iter().map(|it| it.id).collect();
        encode(peer, seq, &ids, items, claims)
    }

    fn bag() -> GroundItem {
        GroundItem {
            id: 7,
            model: 0x1234_5678_9abc_def0,
            pos: [-2338.8, -5532.1, 2.9],
            fwd: [0.0, 0.0, 1.0],
            up: [-1.0, 0.0, 0.0],
            contents: vec![(0xdead_beef, 1), (0x0bad_f00d, 3)],
        }
    }

    #[test]
    fn items_and_claims_round_trip() {
        let claims = [Claim { owner: 42, id: 3 }];
        let p = decode(&wire(99, 5, &[bag()], &claims)).expect("decodes");
        assert_eq!((p.peer, p.seq, p.ids), (99, 5, vec![7]));
        assert_eq!(p.items, vec![bag()]);
        assert_eq!(p.claims, claims.to_vec());
        // Fits easily in one packet even when full.
        let full: Vec<GroundItem> = (1..=MAX_ITEMS as u32)
            .map(|i| GroundItem { id: i, contents: vec![(1, 1); MAX_CONTENTS], ..bag() })
            .collect();
        let ids: Vec<u32> = full.iter().map(|it| it.id).collect();
        let claims: Vec<Claim> = (0..MAX_CLAIMS as u32).map(|i| Claim { owner: 1, id: i + 1 }).collect();
        assert!(encode(1, 1, &ids, &full, &claims).len() <= 1100);
    }

    #[test]
    fn solo_echo_shows_a_copy_and_picking_it_up_removes_the_original() {
        let _g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        set_echo(true);
        set_my_items(vec![bag()]);
        let wire = take_packet(1234).expect("first packet goes out at once");
        // The real packet carries our thing as it is...
        let p = decode(&wire).expect("decodes");
        assert_eq!((p.peer, p.items), (1234, vec![bag()]));
        // ...and the echo shows it 1.2 m to the side, as another player's.
        let remote = remote_items();
        assert_eq!(remote.len(), 1);
        assert_eq!(remote[0].0, ECHO_PEER);
        assert!((remote[0].1.pos[0] - (bag().pos[0] + ECHO_SHIFT)).abs() < 1e-3);
        assert_eq!(remote[0].1.contents, bag().contents);
        // Our own packets coming back never count as another player.
        ingest(&wire);
        assert_eq!(remote_items().len(), 1);
        // Picking up the echo's copy = somebody picked up our thing 7.
        assert!(claims_on_me().is_empty());
        add_claim(ECHO_PEER, 7);
        assert_eq!(claims_on_me(), vec![7]);
        set_echo(false);
        assert!(remote_items().is_empty());
        clear();
    }

    #[test]
    fn drops_get_what_left_with_them() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let (bag, jewel, cash, ammo, gun) = (0xb0, 0x1e, 0xca, 0xa0, 0x99);
        // A bag with 3 jewels and $5,000 in it.
        let mut lost = vec![
            (bag, 1, at(0)),
            (jewel, 2, at(100)),
            (jewel, 1, at(150)),
            (cash, QTY_CASH | 5000, at(200)),
        ];
        let got = take_contents(&mut lost, at(400), false, at(9000)).expect("the bag gets its contents");
        assert_eq!(got, vec![(bag, 1), (jewel, 3), (cash, QTY_CASH | 5000)]);
        assert!(lost.is_empty());

        // A gun with 30 rounds, then a drink 2 s later: each gets its own.
        let mut lost = vec![(gun, QTY_WEAPON | 1, at(0)), (ammo, 30, at(50)), (0xd1, 1, at(2000))];
        let g = take_contents(&mut lost, at(300), true, at(9000)).expect("the gun");
        assert_eq!(g, vec![(gun, QTY_WEAPON | 1), (ammo, 30)]);
        let d = take_contents(&mut lost, at(2300), false, at(9000)).expect("the drink");
        assert_eq!(d, vec![(0xd1, 1)]);
        assert!(lost.is_empty());

        // A plain object never takes a weapon; a gun with no weapon gone is not a drop.
        let mut lost = vec![(gun, QTY_WEAPON | 1, at(0))];
        assert!(take_contents(&mut lost, at(100), false, at(9000)).is_none());
        let mut lost = vec![(ammo, 5, at(0))];
        assert!(take_contents(&mut lost, at(100), true, at(9000)).is_none());
        // Something that left long before is not part of it.
        let mut lost = vec![(bag, 1, at(0))];
        assert!(take_contents(&mut lost, at(4000), false, at(9000)).is_none());
        assert_eq!(lost.len(), 1);
        // Gone only since this very look (maybe a misread): not yet.
        let mut lost = vec![(jewel, 4, at(1000))];
        assert!(take_contents(&mut lost, at(500), false, at(1100)).is_none());
        assert_eq!(take_contents(&mut lost, at(500), false, at(1400)), Some(vec![(jewel, 4)]));
    }

    #[test]
    fn late_packets_and_claims_never_bring_a_thing_back() {
        let _g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        set_echo(false);
        let friend = 0x5151;
        // The friend's list #2 (bag on the ground), then #3 (gone: picked up), then a late #2.
        ingest(&wire(friend, 2, &[bag()], &[]));
        assert_eq!(remote_items().len(), 1);
        ingest(&wire(friend, 3, &[], &[]));
        ingest(&wire(friend, 2, &[bag()], &[]));
        assert!(remote_items().is_empty(), "a late packet must not bring it back");

        // We pick up the friend's bag: the claim goes out while its list still shows the bag...
        ingest(&wire(friend, 4, &[bag()], &[]));
        add_claim(friend, bag().id);
        {
            let mut l = LOCAL.lock().unwrap();
            l.claims[0].1 = Instant::now() - Duration::from_secs(60);
            l.last_tx = None;
        }
        let cl = decode(&take_packet(77).unwrap()).unwrap().claims;
        assert_eq!(cl, vec![Claim { owner: friend, id: bag().id }], "kept while the owner still has it");
        // ...and stops once the owner has removed it.
        ingest(&wire(friend, 5, &[], &[]));
        LOCAL.lock().unwrap().last_tx = None;
        let cl = decode(&take_packet(77).unwrap()).unwrap().claims;
        assert!(cl.is_empty());
        clear();
    }

    #[test]
    fn nonsense_quantities_are_never_given() {
        let mut it = bag();
        it.contents = vec![
            (0x11, 3),
            (0x22, QTY_CASH | 2500),
            (0x33, QTY_WEAPON | 9),
            (0x44, MAX_COUNT + 1),
            (0x55, QTY_CASH | (MAX_CASH + 1)),
            (0x66, QTY_CASH | QTY_WEAPON | 1),
            (0, 1),
            (0x77, 0),
        ];
        let items = decode(&wire(1, 1, &[it], &[])).unwrap().items;
        assert_eq!(items[0].contents, vec![(0x11, 3), (0x22, QTY_CASH | 2500), (0x33, QTY_WEAPON | 1)]);
    }

    #[test]
    fn shooting_and_buying_are_not_drops() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let (ammo, cash, gun, drink) = (0xa0, 0xca, 0x99, 0xd1);
        // Shooting: ammo goes while the clip changes. Buying: money goes while a drink comes in.
        let mut lost = vec![(ammo, 3, at(100)), (cash, QTY_CASH | 20, at(0)), (drink, 1, at(5000))];
        let spent = drop_spent(&mut lost, Some(at(300)), Some(at(400)));
        assert_eq!(spent, vec![(ammo, 3), (cash, QTY_CASH | 20)]);
        assert_eq!(lost.len(), 1);
        // Dropping a gun changes the clip too, but its ammo goes with it.
        let mut lost = vec![(gun, QTY_WEAPON | 1, at(0)), (ammo, 30, at(50))];
        assert!(drop_spent(&mut lost, Some(at(60)), None).is_empty());
        assert_eq!(lost.len(), 2);
        // Money dropped with nothing coming in stays a drop.
        let mut lost = vec![(cash, QTY_CASH | 5000, at(0))];
        assert!(drop_spent(&mut lost, Some(at(0)), Some(at(9000))).is_empty());
    }

    #[test]
    fn broken_packets_are_refused() {
        let w = wire(99, 5, &[bag()], &[]);
        for cut in [HDR - 1, HDR + 3, w.len() - 1] {
            assert!(decode(&w[..cut]).is_none(), "cut at {cut}");
        }
        let mut bad = w.clone();
        bad[6] = 200;
        assert!(decode(&bad).is_none());
        // A thing with an impossible position is dropped, the rest kept.
        let mut nan = bag();
        nan.id = 8;
        nan.pos[0] = f32::NAN;
        let items = decode(&wire(1, 1, &[nan, bag()], &[])).expect("decodes").items;
        assert_eq!(items.len(), 1);
        // Details of a thing that is not in the list are not taken.
        let stray = decode(&encode(1, 1, &[9], &[bag()], &[])).expect("decodes");
        assert!(stray.items.is_empty());
    }

    #[test]
    fn a_player_who_leaves_takes_its_things() {
        let _g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        set_echo(false);
        let friend = 0x6161;
        ingest(&wire(friend, 1, &[bag()], &[]));
        assert_eq!(remote_items().len(), 1);
        forget_peer(friend);
        assert!(remote_items().is_empty());
        // A packet of theirs that was still on its way changes nothing.
        ingest(&wire(friend, 2, &[bag()], &[]));
        assert!(remote_items().is_empty());
        clear();
        ingest(&wire(friend, 3, &[bag()], &[]));
        assert_eq!(remote_items().len(), 1, "a new session starts clean");
        clear();
    }

    #[test]
    fn many_things_all_get_there_and_stay() {
        let _g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        set_echo(false);
        let friend = 0x5151;
        let send = || {
            LOCAL.lock().unwrap().last_tx = None;
            let mut p = decode(&take_packet(77).expect("due")).expect("decodes");
            assert!(p.items.len() <= PAGE_ITEMS);
            p.peer = friend;
            ingest_from(p);
        };
        let many: Vec<GroundItem> = (1..=30).map(|i| GroundItem { id: i, ..bag() }).collect();
        set_my_items(many.clone());
        // All 30 are listed at once, and all have their details after a few packets.
        for _ in 0..(30 / PAGE_ITEMS + 1) {
            send();
        }
        assert_eq!(remote_items().len(), 30);
        // One rolls away: its new spot goes in the very next packet.
        let mut moved = many.clone();
        moved[20].pos[0] += 3.0;
        set_my_items(moved.clone());
        send();
        let r = remote_items();
        assert_eq!(r.iter().find(|(_, it)| it.id == 21).unwrap().1.pos, moved[20].pos);
        // Rounds go on: every thing keeps its details (none disappears).
        for _ in 0..20 {
            send();
            assert_eq!(remote_items().len(), 30);
        }
        // One picked up: gone at once.
        moved.remove(0);
        set_my_items(moved);
        send();
        assert_eq!(remote_items().len(), 29);
        assert!(!remote_items().iter().any(|(_, it)| it.id == 1));
        clear();
    }
}
