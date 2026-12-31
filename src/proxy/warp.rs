//! Going to another world.
//!
//! `/warp` is ours and never reaches the server. We leave the world and send
//! `join_request` the moment the world menu arrives (about 0.4 s in total;
//! the old fixed 1.5 s wait is gone). `/back`, `/list`, `/save`, `/relog`
//! and the vend finder go the same way. A short cooldown keeps it from being
//! spammed.

use std::time::{Duration, Instant};

use super::commands::{say, warn};
use super::effect::Effect;
use super::interceptor::Interceptor;

/// Minimum time between two warps.
pub const COOLDOWN: Duration = Duration::from_secs(3);
/// Give up waiting for the world menu after this.
const MENU_TIMEOUT: Duration = Duration::from_secs(5);
/// Give up waiting to enter an SB/BC target world after this.
const SB_WALK_TIMEOUT: Duration = Duration::from_secs(20);
/// Maximum distance (in blocks) to walk away from the white door after an SB/BC warp.
const SB_WALK_MAX_DIST: i32 = 5;
/// World and target tile to go to when Grumbleteeth is contracted.
pub const GRUMBLE_WORLD: &str = "MEMOBUT";
pub const GRUMBLE_TILE: (i32, i32) = (44, 24);

#[derive(Debug, Clone)]
pub enum SpawnWalkGoal {
    /// Auto SB/BC warp: pick a random reachable tile up to 5 blocks from the white door.
    RandomNearDoor,
    /// Vend Finder or Grumbleteeth warp: walk step-by-step to this specific tile.
    ToTile(i32, i32),
}

#[derive(Debug, Default)]
pub struct Warp {
    /// We left; join this world when the world menu comes.
    join_on_menu: Option<(String, Instant)>,
    /// Pending walk to start once we spawn inside the target world.
    spawn_walk: Option<(String, SpawnWalkGoal, Instant)>,
    /// Retry warping to `GRUMBLE_WORLD` once warp cooldown expires.
    pending_grumble_warp: bool,
    last: Option<Instant>,
}

impl Warp {
    /// World we are about to join, for tests.
    #[cfg(test)]
    pub fn pending(&self) -> Option<&str> {
        self.join_on_menu.as_ref().map(|(w, _)| w.as_str())
    }
}

/// `/warp <world>`.
pub fn warp(ic: &mut Interceptor, args: &[&str]) {
    let Some(world) = args.first() else {
        warn(ic, format!("Usage: {}warp <world>", ic.cfg.command.prefix));
        return;
    };
    let world = world.to_ascii_uppercase();
    if world.len() > 23 || !world.chars().all(|c| c.is_ascii_alphanumeric()) {
        warn(ic, "Invalid world name (letters and digits, max 23)");
        return;
    }
    if world == "EXIT" {
        warn(ic, "Use the exit door, or /exit");
        return;
    }
    if ic.warp.last.is_none_or(|t| t.elapsed() >= COOLDOWN) {
        say(ic, format!("Warping to `w{world}``..."));
    }
    go_to(ic, &world);
}

/// Goes to `world` (`NAME` or `NAME|DOOR`): leave, then join as soon as the
/// world menu arrives.
pub fn go_to(ic: &mut Interceptor, world: &str) {
    let world = world.to_ascii_uppercase();
    if let Some(t) = ic.warp.last {
        let left = COOLDOWN.saturating_sub(t.elapsed());
        if !left.is_zero() {
            warn(ic, format!("Wait {:.1} s before warping again", left.as_secs_f32()));
            return;
        }
    }
    ic.warp.last = Some(Instant::now());
    if ic.session.world.is_some() {
        ic.emit(Effect::quit_to_exit());
        ic.warp.join_on_menu = Some((world, Instant::now()));
    } else {
        ic.emit(Effect::join_world(&world));
    }
}

/// Warps to `world` and schedules a step-by-step walk to `goal` once spawned there.
pub fn go_to_and_walk(ic: &mut Interceptor, world: &str, goal: SpawnWalkGoal) {
    let clean_world = world.to_ascii_uppercase();
    ic.warp.spawn_walk = Some((clean_world.clone(), goal, Instant::now()));
    go_to(ic, &clean_world);
}
/// `/autosb [on|off]`.
pub fn auto_sb(ic: &mut Interceptor, args: &[&str]) {
    let on = match args.first().copied() {
        Some("on" | "1" | "true") => true,
        Some("off" | "0" | "false") => false,
        _ => !ic.features.auto_sb,
    };
    ic.features.auto_sb = on;
    let state = if on { "`2on``" } else { "`4off``" };
    say(ic, format!("Auto SB/BC warp {state}"));
}

/// Warps automatically to the world mentioned in an SB/BC `OnConsoleMessage`.
pub fn on_console_message(ic: &mut Interceptor, text: &str) {
    if !ic.features.auto_sb || ic.session.grumbleteeth {
        return;
    }
    let Some(world) = parse_broadcast_world(text) else { return };
    if ic.session.world.as_deref().is_some_and(|w| w.eq_ignore_ascii_case(&world)) {
        return;
    }
    if ic.warp.last.is_some_and(|t| t.elapsed() < COOLDOWN) {
        return;
    }
    say(ic, format!("Auto SB/BC: warping to `w{world}``..."));
    go_to_and_walk(ic, &world, SpawnWalkGoal::RandomNearDoor);
}

/// `/grumble [on|off]`: toggle or manually set Grumbleteeth surgery state.
pub fn grumble(ic: &mut Interceptor, args: &[&str]) {
    match args.first().copied() {
        Some("on" | "1" | "true") => trigger_grumbleteeth(ic),
        Some("off" | "0" | "false") => clear_grumbleteeth(ic),
        _ => {
            if ic.session.grumbleteeth {
                clear_grumbleteeth(ic);
            } else {
                trigger_grumbleteeth(ic);
            }
        }
    }
}

/// Detects Grumbleteeth added / cured from server `OnConsoleMessage` / `OnTextOverlay`.
pub fn on_malady_message(ic: &mut Interceptor, text: &str) {
    let plain = super::session::strip_colors(text);
    // Ignore player chat channels so other players cannot spoof Grumbleteeth.
    if plain.contains("_CT:[W]_")
        || plain.contains("_CT:[SB]_")
        || plain.contains("_CT:[BC]_")
        || plain.contains("player_chat=")
    {
        return;
    }
    if let Some((name, added, _)) = super::session::parse_mod(text) {
        let lower = name.to_ascii_lowercase();
        if lower.contains("grumbleteeth") {
            if added {
                trigger_grumbleteeth(ic);
            } else {
                clear_grumbleteeth(ic);
            }
            return;
        }
        if added && lower.starts_with("recovering") && ic.session.grumbleteeth {
            clear_grumbleteeth(ic);
            return;
        }
    }
    let lower = plain.to_ascii_lowercase();
    if !lower.contains("grumbleteeth") {
        return;
    }
    if lower.contains("mod removed") || lower.contains("cured") || lower.contains("no longer") {
        clear_grumbleteeth(ic);
    } else if lower.contains("mod added")
        || lower.contains("malady")
        || lower.contains("doctor")
        || lower.contains("infected")
        || lower.contains("contracted")
        || lower.contains("have grumbleteeth")
        || lower.contains("suffering")
    {
        trigger_grumbleteeth(ic);
    }
}

/// Marks Grumbleteeth active, pauses spam/auto-SB, and heads to `MEMOBUT (44, 24)`.
pub fn trigger_grumbleteeth(ic: &mut Interceptor) {
    let already = ic.session.grumbleteeth;
    ic.session.grumbleteeth = true;
    if !already {
        tracing::warn!(
            "Grumbleteeth detected! Warping to {GRUMBLE_WORLD} ({}, {}), pausing spam",
            GRUMBLE_TILE.0,
            GRUMBLE_TILE.1
        );
        warn(
            ic,
            format!(
                "Grumbleteeth! Surg gerekiyor -> {GRUMBLE_WORLD} ({}, {})",
                GRUMBLE_TILE.0, GRUMBLE_TILE.1
            ),
        );
        go_for_grumbleteeth(ic);
    }
}

/// Clears Grumbleteeth once cured.
pub fn clear_grumbleteeth(ic: &mut Interceptor) {
    if ic.session.grumbleteeth {
        ic.session.grumbleteeth = false;
        ic.warp.pending_grumble_warp = false;
        tracing::info!("Grumbleteeth cleared; spam/auto-SB resumed if enabled");
        say(ic, "Grumbleteeth iyilesti!");
    }
}

fn go_for_grumbleteeth(ic: &mut Interceptor) {
    if ic
        .session
        .world
        .as_deref()
        .is_some_and(|w| w.eq_ignore_ascii_case(GRUMBLE_WORLD))
    {
        ic.warp.pending_grumble_warp = false;
        if let Some((start, net_id)) = super::teleport::walk_start(ic) {
            super::pathing::walk_to_tile_after(ic, start, net_id, GRUMBLE_TILE, Duration::ZERO);
        }
        return;
    }
    if ic.warp.last.is_some_and(|t| t.elapsed() < COOLDOWN) {
        ic.warp.pending_grumble_warp = true;
        return;
    }
    ic.warp.pending_grumble_warp = false;
    go_to_and_walk(
        ic,
        GRUMBLE_WORLD,
        SpawnWalkGoal::ToTile(GRUMBLE_TILE.0, GRUMBLE_TILE.1),
    );
}

/// Retries pending Grumbleteeth warp as soon as the warp cooldown expires.
pub fn tick(ic: &mut Interceptor) {
    if ic.warp.pending_grumble_warp
        && ic.session.grumbleteeth
        && ic.warp.last.is_none_or(|t| t.elapsed() >= COOLDOWN)
    {
        go_for_grumbleteeth(ic);
    }
}

/// After spawning in a target world, executes any pending post-warp walk
/// (`RandomNearDoor` for SB/BC or `ToTile` for Vend Finder).
pub fn on_local_spawn(ic: &mut Interceptor) {
    let Some((target, goal, at)) = ic.warp.spawn_walk.clone() else { return };
    if at.elapsed() > SB_WALK_TIMEOUT {
        tracing::warn!("spawn walk expired waiting for {target}");
        ic.warp.spawn_walk = None;
        return;
    }
    let world_now = ic.session.world.as_deref();
    if !world_now.is_some_and(|w| w.eq_ignore_ascii_case(&target)) {
        // Ignore leftover OnSetPos / OnSpawn from the world we are leaving.
        tracing::debug!("spawn walk waiting: in {world_now:?}, expected {target}");
        return;
    }
    let Some(map) = ic.world.as_ref() else {
        tracing::warn!("spawn walk skipped: world map not available for {target}");
        ic.warp.spawn_walk = None;
        return;
    };
    let (Some(pos), Some(net_id)) = (ic.session.pos, ic.session.net_id) else {
        tracing::info!("spawn walk waiting for pos/net_id (pos={:?}, net_id={:?})", ic.session.pos, ic.session.net_id);
        return;
    };
    ic.warp.spawn_walk = None;
    let start = super::teleport::tile_of(pos);
    let user = ic.session.user_id.unwrap_or(0) as u32;
    match goal {
        SpawnWalkGoal::RandomNearDoor => {
            let Some((dest, path)) = pick_random_walk_target(map, &ic.items, user, start, SB_WALK_MAX_DIST, rand_seed()) else {
                tracing::warn!("auto sb/bc walk: no reachable tile within {SB_WALK_MAX_DIST} blocks of white door {start:?}");
                return;
            };
            let steps = path.len();
            say(ic, format!("Auto SB/BC: walking to `w({}, {})`` ({steps} steps)", dest.0, dest.1));
            // Wait briefly after spawn so the server finishes initial spawn state before moving.
            super::teleport::walk_stepwise(ic, start, &path, net_id, Duration::from_millis(800));
        }
        SpawnWalkGoal::ToTile(vx, vy) => {
            super::pathing::walk_to_tile_after(ic, start, net_id, (vx, vy), Duration::from_millis(800));
        }
    }
}

fn rand_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    nanos ^ nanos.rotate_left(17) ^ 0x9e37_79b9_7f4a_7c15
}

fn pick_random_walk_target(
    map: &super::world::WorldMap,
    items: &crate::items::ItemNames,
    user_id: u32,
    start: (i32, i32),
    max_dist: i32,
    mut state: u64,
) -> Option<((i32, i32), Vec<(i32, i32)>)> {
    let mut candidates = Vec::new();
    for dx in -max_dist..=max_dist {
        for dy in -max_dist..=max_dist {
            if (dx == 0 && dy == 0) || dx.abs() + dy.abs() > max_dist {
                continue;
            }
            candidates.push((start.0 + dx, start.1 + dy));
        }
    }
    // Fisher-Yates shuffle with a tiny xorshift64 PRNG so we avoid adding a crate.
    for i in (1..candidates.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let j = (state as usize) % (i + 1);
        candidates.swap(i, j);
    }
    // Prefer tiles that have solid ground right underneath so the bot doesn't
    // try to stand in mid-air after spawning at the white door.
    let mut fallback = None;
    for dest in candidates {
        if !super::teleport::passable(map, items, user_id, dest.0, dest.1, (0, 0)) {
            continue;
        }
        let Some(path) = super::teleport::find_path(map, items, user_id, start, dest) else {
            continue;
        };
        if path.is_empty() || path.len() > (max_dist as usize) * 2 {
            continue;
        }
        let grounded = !super::teleport::passable(map, items, user_id, dest.0, dest.1 + 1, (0, 1));
        if grounded {
            return Some((dest, path));
        }
        if fallback.is_none() {
            fallback = Some((dest, path));
        }
    }
    fallback
}

/// Extracts the world name from a Growtopia SB/BC broadcast console message.
fn parse_broadcast_world(text: &str) -> Option<String> {
    let clean = super::session::strip_colors(text);
    // Require the server's broadcast channel tag (and reject world chat) so
    // normal player messages cannot spoof a warp.
    let header_end = clean.find(" ").unwrap_or(clean.len());
    let header = &clean[..header_end];
    if !header.contains("_CT:[SB]_") && !header.contains("_CT:[BC]_") {
        return None;
    }
    let (_, after_in) = clean.split_once(" in [")?;
    let (raw_world, _) = after_in.split_once(']')?;
    let world = raw_world.trim().to_ascii_uppercase();
    if world.is_empty() || world.len() > 23 || !world.chars().all(|c| c.is_ascii_alphanumeric()) || world == "EXIT" {
        return None;
    }
    Some(world)
}

/// `OnRequestWorldSelectMenu`: we are out, join right away if we meant to.
pub fn on_world_menu(ic: &mut Interceptor) {
    if let Some((world, at)) = ic.warp.join_on_menu.take() {
        if at.elapsed() <= MENU_TIMEOUT {
            ic.emit(Effect::join_world(&world));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::protocol::message::encode_text;
    use crate::protocol::{MessageType, Variant};
    use crate::proxy::Direction;
    use crate::proxy::interceptor::Verdict;
    use std::sync::Arc;

    fn ic() -> Interceptor {
        let mut cfg = Config::default();
        cfg.log.text = false;
        cfg.log.variant = false;
        let mut ic = Interceptor::new(Arc::new(cfg));
        ic.session.enter_world("START".into());
        ic
    }

    fn to_server(effects: &[Effect]) -> Vec<String> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::ToServer(b) => Some(String::from_utf8_lossy(&b[4..]).trim_end_matches('\0').to_string()),
                _ => None,
            })
            .collect()
    }

    fn world_menu(ic: &mut Interceptor) {
        let call = Effect::client_call(-1, vec![Variant::String("OnRequestWorldSelectMenu".into()), Variant::String(String::new())]);
        let Effect::ToClient(bytes) = call else { panic!() };
        ic.handle(Direction::ToClient, &bytes);
    }

    #[test]
    fn typed_warp_never_reaches_the_server() {
        let mut ic = ic();
        let typed = encode_text(MessageType::GenericText, "action|input\n|text|/warp buyall");
        assert_eq!(ic.handle(Direction::ToServer, &typed), Verdict::Drop);
        assert_eq!(to_server(&ic.take_effects()), vec!["action|quit_to_exit\n"]);
        // Joined the moment the menu shows up, no fixed wait.
        world_menu(&mut ic);
        assert_eq!(to_server(&ic.take_effects()), vec!["action|join_request\nname|BUYALL\ninvitedWorld|0\n"]);
    }

    #[test]
    fn short_cooldown() {
        let mut ic = ic();
        go_to(&mut ic, "A");
        world_menu(&mut ic);
        ic.take_effects();
        ic.session.enter_world("A".into());
        go_to(&mut ic, "B");
        assert!(to_server(&ic.take_effects()).is_empty());
        ic.warp.last = Some(Instant::now() - COOLDOWN);
        go_to(&mut ic, "B");
        assert_eq!(to_server(&ic.take_effects()), vec!["action|quit_to_exit\n"]);
    }

    #[test]
    fn from_the_menu_joins_at_once() {
        let mut ic = ic();
        ic.session.leave_world();
        go_to(&mut ic, "shop|door1");
        assert_eq!(to_server(&ic.take_effects()), vec!["action|join_request\nname|SHOP|DOOR1\ninvitedWorld|0\n"]);
    }

    #[test]
    fn parses_sb_and_bc_worlds() {
        let sb = "CP:_PL:0_OID:_CT:[SB]_ `5** from `2Alice`` in [`$MYWORLD``] ** : `$$selling cheap``";
        let bc = "CP:_PL:0_OID:_CT:[BC]_ `5** from `2Bob`` in [`$STORE123``] ** : `$$free items``";
        let chat = "CP:_PL:0_OID:_CT:[W]_ `6<`2Troll``>`` _CT:[SB]_ in [SCAMWORLD]";
        assert_eq!(parse_broadcast_world(sb).as_deref(), Some("MYWORLD"));
        assert_eq!(parse_broadcast_world(bc).as_deref(), Some("STORE123"));
        assert_eq!(parse_broadcast_world(chat), None);
    }

    #[test]
    fn random_walk_skips_blocked_tiles() {
        use crate::items::ItemNames;
        use crate::proxy::world::{Tile, WorldMap};
        let dirt: u16 = 2;
        let items = ItemNames::with_collision(&[(dirt as u32, 1)]);
        // 15x5 world: surround (7, 2) with dirt except (8, 2) and (9, 2).
        let (w, h) = (15i32, 5i32);
        let mut tiles = vec![Tile { fg: dirt, ..Default::default() }; (w * h) as usize];
        for (x, y) in [(7, 2), (8, 2), (9, 2)] {
            tiles[(y * w + x) as usize].fg = 0;
        }
        let map = WorldMap { name: "T".into(), width: w as u32, height: h as u32, tiles, last_object_uid: Some(0), objects: Vec::new() };
        let (dest, path) = pick_random_walk_target(&map, &items, 0, (7, 2), 5, 42).unwrap();
        assert!(dest == (8, 2) || dest == (9, 2));
        assert!(!path.is_empty());
        assert_eq!(path.last(), Some(&dest));
    }

    #[test]
    fn grumbleteeth_warps_to_memobut_and_pauses_spam() {
        let mut ic = ic();
        ic.features.spam.running = true;
        ic.features.spam.text1 = "hello".into();
        ic.features.auto_sb = true;

        // Player chat mentioning Grumbleteeth (even with mod-like parens) must not trigger.
        on_malady_message(&mut ic, "CP:_PL:0_OID:_CT:[W]_ `6<`2Troll``>`` (`$Malady: Grumbleteeth!`` mod added)");
        assert!(!ic.session.grumbleteeth);

        // Real server malady message triggers warp to MEMOBUT and pauses spam.
        on_malady_message(
            &mut ic,
            "Your teeth start chattering! (`$Malady: Grumbleteeth!`` mod added)",
        );
        assert!(ic.session.grumbleteeth);
        assert_eq!(ic.warp.pending(), Some("MEMOBUT"));
        assert!(matches!(
            ic.warp.spawn_walk,
            Some((ref w, SpawnWalkGoal::ToTile(44, 24), _)) if w == "MEMOBUT"
        ));

        // Spam is suppressed while Grumbleteeth is active.
        ic.take_effects();
        ic.tick();
        assert!(to_server(&ic.take_effects()).is_empty());

        // Curing via Recovering mod clears Grumbleteeth.
        on_malady_message(
            &mut ic,
            "You are recovering from surgery. (`$Recovering`` mod added, `$1 hour`` left)",
        );
        assert!(!ic.session.grumbleteeth);
    }

    #[test]
    fn bad_names_do_nothing() {
        let mut ic = ic();
        warp(&mut ic, &["a-b"]);
        assert!(to_server(&ic.take_effects()).is_empty());
    }
}
