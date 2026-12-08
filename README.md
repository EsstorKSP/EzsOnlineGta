# EzsOnlineGta

**Online co-op for GTA VI: play the story world together with a friend.**

EzsOnlineGta (in-game: **EzsMenu**) is a peer-to-peer co-op mod written in Rust. It loads as a
`dxgi.dll` (DirectX 12 proxy), draws its own small overlay menu, and connects two players
directly over UDP. Each of you keeps playing your own save, and you see your friend moving,
driving, aiming and fighting in your world — and they see you in theirs.

> Experimental. Both players must run **the same EzsMenu version**.

---

## What is synced

| Area | What you see |
| --- | --- |
| **Movement** | Your friend walks, runs and jumps with real game animations, smoothed to hide lag. |
| **Look** | Their character, outfit, hair and accessories update live. |
| **Vehicles** | Their car follows smoothly, even at high speed. Walk up to their car and press the normal *enter* button to ride as a passenger. |
| **Aiming & gunfire** | Their copy aims where they aim and fires real bullets: muzzle flash, sound, tracers, impacts and broken glass. |
| **Health & death** | A health bar under their name tag. If they die, their copy falls; when they respawn, it comes back. |
| **Shared world** *(host option)* | Both players see the host's NPCs, traffic and police in the same places. Kills and injuries are shared. People cower when someone shoots and raise their hands when aimed at. |
| **Police & enemies** | Cops and armed NPCs shoot at **both** players. Crimes by either player bring the police to the group. |
| **Dropped items** | Anything dropped (weapons with ammo, loot bags, drinks, cash inside bags) stays on the ground for both players until someone picks it up. |
| **Weather & time** | Kept the same for both players. |

What is **not** shared: missions, story progress and account money (only cash inside dropped
items moves between players).

---

## Install

You need the game closed while installing.

1. Download the latest zip from **[Releases](../../releases)**, or build it yourself (see below).
2. Copy `dxgi.dll` and the `menyooStuff` folder into the folder the game is launched from
   (the one with the game's `.exe`).
3. **Host only:** allow **UDP port 7788** in Windows Firewall. Answering *Allow* to the
   Windows prompt the first time you host is enough.

To uninstall, delete `dxgi.dll` and `menyooStuff`.

If the menu does not show up, check `menyooStuff/menyoo_proxy.log` — it should say
`overlay ready`.

---

## Play together

The easiest way to connect over the internet is a free virtual LAN such as
**[Radmin VPN](https://www.radmin-vpn.com/)**. Both players join the same network; each one
gets an address starting with `26.`.

1. Both players load into free roam (not inside a mission).
2. **Host:** open the menu → **Sala** (Lobby) tab → **Crear sala** (*Host lobby*).
3. **Friend:** open the menu → **Sala** tab →
   - try **Buscar salas en mi red** (*Find lobbies on my network*) first;
   - otherwise **Unirse por IP** (*Join by address*) and type the host's address with the
     port, e.g. `26.123.45.67:7788`.
4. When the top bar shows **Conectado** (*Connected*) with your ping, you're in.
   **Mundo** (World) tab → **Ir hasta mi amigo** teleports you next to each other.
5. **Host, optional:** **Mundo** tab → **Compartir NPCs, tráfico y policía** to share the
   world (experimental).

To leave: **Sala** tab → **Salir / cerrar la sala**.

### Menu controls

| Action | Keyboard / mouse | Controller |
| --- | --- | --- |
| Open / close | `F4` | `RB` + D-pad left |
| Move | Arrow keys | D-pad |
| Select | `Enter` / click | `A` |
| Switch tab | Left / Right arrows / click | D-pad left / right |
| Back | `Backspace` | `B` |
| Pick up a dropped item | `E` | D-pad right |

The menu has four tabs: **Sala** (lobby), **Avatar** (your look), **Mundo** (world) and
**Prueba** (a solo test mode that replays a recording of yourself as a fake friend, using the
same network path a real friend uses).

---

## Build from source

Requirements: Windows, Rust **1.88+** (edition 2024), MSVC toolchain.

```powershell
cargo build --release
```

The mod is `target/release/dxgi.dll`. Run the tests with:

```powershell
cargo test --release --lib
```

### Where things live

| File | What it does |
| --- | --- |
| `src/coop.rs` | Lobby, UDP sockets, player packets, interpolation, record / replay. |
| `src/coop_world.rs` | Host-authoritative world sync: NPCs, traffic, police, shooters and targets. |
| `src/coop_items.rs` | Shared dropped items. |
| `src/hook.rs` | Game side: player copies, aiming and gunfire, health and death, police, items. |
| `src/menu.rs`, `src/render.rs` | The EzsMenu overlay and name tags. |

---

## Troubleshooting

- **Stuck on "Conectando..." (Connecting):** the host receives nothing. Check the address, that
  both players are on the same Radmin network, and the host's firewall (UDP 7788).
- **A car copy appears stuck to the driver's car:** the two players have different versions.
- **Anything else:** send `menyooStuff/coop_debug.log` — it logs connection, sync, shots,
  police and item events.

---

## Credits & license

Created by **[EsstorKSP](https://github.com/EsstorKSP)**.

The overlay, renderer and engine hooks started from
[menyoo-dx12](https://github.com/joeplenty/menyoo-dx12) by joeplenty. Released under the
[MIT License](LICENSE).

This is a fan-made mod, not affiliated with or endorsed by Rockstar Games or Take-Two
Interactive.
