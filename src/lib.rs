use horizon_mod_sdk::server::{
    Argument, Args, BlockPos, Player, Registration, ServerMod, players, server_commands, world,
};
use std::collections::{HashMap, HashSet, VecDeque};

/// Extra blocks the Excavator takes of the block you broke.
const MAX_EXTRA: usize = 63;
/// Extra ore blocks of one vein.
const MAX_VEIN: usize = 64;
/// Logs of one tree: more than this and the rest stays. Two commands each, a few ticks for a big tree.
const MAX_TREE: usize = 400;
/// Operator level the commands run at.
const OP: u8 = 2;
/// Commands sent each tick from the queue (a hook may send 64, the scoreboard uses a few).
const PER_TICK: usize = 50;
/// Commands waiting: more than this and new ones are dropped.
const MAX_QUEUE: usize = 8000;
/// The name the Excavator tool must have (rename it at an anvil). Exactly as written.
const NAME: &str = "EXCAVATOR";

/// Sneak time of each player (the game counts it), the value last tick, and the change this tick.
const SETUP: [&str; 3] = [
    "scoreboard objectives add pr_sn minecraft.custom:minecraft.sneak_time",
    "scoreboard objectives add pr_sp dummy",
    "scoreboard objectives add pr_sd dummy",
];
/// Every tick: pr_sd is how much sneak time was added since the last tick (1 while sneaking).
const EACH_TICK: [&str; 3] = [
    "execute as @a run scoreboard players operation @s pr_sd = @s pr_sn",
    "execute as @a run scoreboard players operation @s pr_sd -= @s pr_sp",
    "execute as @a run scoreboard players operation @s pr_sp = @s pr_sn",
];

type P = [i32; 3];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Class {
    Pickaxe,
    Axe,
    Shovel,
}

impl Class {
    fn tool(self) -> &'static str {
        match self {
            Class::Pickaxe => "#minecraft:pickaxes",
            Class::Axe => "#minecraft:axes",
            Class::Shovel => "#minecraft:shovels",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Log,
    Ore,
}

/// `minecraft:oak_log[axis=y]` -> `minecraft:oak_log`.
fn block_id(state: &str) -> &str {
    state.split('[').next().unwrap_or(state)
}

/// Logs of one wood are one tree; an ore and its deepslate version are one vein.
fn family(id: &str) -> Option<(Kind, String)> {
    let name = id.strip_prefix("minecraft:").unwrap_or(id);
    for suffix in ["_log", "_wood", "_stem", "_hyphae"] {
        let Some(base) = name.strip_suffix(suffix) else {
            continue;
        };
        let base = base.strip_prefix("stripped_").unwrap_or(base);
        // Pumpkin and melon stems are crops: only the nether's stems are trees.
        if (suffix == "_stem" || suffix == "_hyphae") && base != "crimson" && base != "warped" {
            return None;
        }
        return Some((Kind::Log, base.to_string()));
    }
    if name == "ancient_debris" {
        return Some((Kind::Ore, name.to_string()));
    }
    let base = name.strip_suffix("_ore")?;
    Some((Kind::Ore, base.strip_prefix("deepslate_").unwrap_or(base).to_string()))
}

/// The tool a block is broken with, for the blocks the Excavator handles.
fn class_of(id: &str) -> Option<Class> {
    match family(id) {
        Some((Kind::Log, _)) => return Some(Class::Axe),
        Some((Kind::Ore, _)) => return Some(Class::Pickaxe),
        None => {}
    }
    let name = id.strip_prefix("minecraft:")?;
    const SOFT: [&str; 17] = [
        "dirt", "coarse_dirt", "rooted_dirt", "grass_block", "dirt_path", "podzol", "mycelium", "sand",
        "red_sand", "gravel", "clay", "snow_block", "snow", "soul_sand", "soul_soil", "mud", "farmland",
    ];
    const HARD: [&str; 11] = [
        "stone", "deepslate", "andesite", "diorite", "granite", "tuff", "netherrack", "basalt", "calcite",
        "dripstone", "terracotta",
    ];
    if name.ends_with("_planks") {
        Some(Class::Axe)
    } else if HARD.iter().any(|h| name.contains(h)) {
        Some(Class::Pickaxe)
    } else if SOFT.contains(&name) {
        Some(Class::Shovel)
    } else {
        None
    }
}

/// True for the leaves (or nether caps) a tree grows by itself: not the ones a player placed.
fn grown_by_itself(state: &str) -> bool {
    let id = block_id(state);
    (id.ends_with("_leaves") && state.contains("persistent=false")) || id.ends_with("_wart_block")
}

/// The blocks joined to `start` (diagonals count) that `wanted` accepts, nearest first. `seen` is
/// told about every block looked at. It stops at `limit` blocks, `search` looks or `reach` away.
fn grow(
    get: &dyn Fn(P) -> Option<String>,
    start: P,
    limit: usize,
    reach: [i32; 3],
    search: usize,
    wanted: &dyn Fn(&str) -> bool,
    seen: &mut dyn FnMut(&str),
) -> Vec<P> {
    let mut visited: HashSet<P> = HashSet::new();
    let mut queue: VecDeque<P> = VecDeque::new();
    let mut found = Vec::new();
    let mut looked = 0;
    visited.insert(start);
    queue.push_back(start);
    while let Some(c) = queue.pop_front() {
        for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    let p = [c[0] + dx, c[1] + dy, c[2] + dz];
                    if (0..3).any(|i| (p[i] - start[i]).abs() > reach[i]) || !visited.insert(p) {
                        continue;
                    }
                    looked += 1;
                    if looked > search {
                        return found;
                    }
                    let Some(state) = get(p) else {
                        continue;
                    };
                    seen(&state);
                    if wanted(block_id(&state)) {
                        found.push(p);
                        if found.len() >= limit {
                            return found;
                        }
                        queue.push_back(p);
                    }
                }
            }
        }
    }
    found
}

/// The whole tree the log at `start` belongs to, or nothing if it is not a tree that grew by itself
/// (a log house stays standing).
fn tree(get: &dyn Fn(P) -> Option<String>, start: P, base: &str) -> Vec<P> {
    let mut natural = false;
    let logs = grow(
        get,
        start,
        MAX_TREE,
        [24, 60, 24],
        6000,
        &|id| family(id) == Some((Kind::Log, base.to_string())),
        &mut |state| natural |= grown_by_itself(state),
    );
    if natural { logs } else { Vec::new() }
}

/// The ore blocks of the vein the block at `start` was part of.
fn vein(get: &dyn Fn(P) -> Option<String>, start: P, base: &str) -> Vec<P> {
    grow(
        get,
        start,
        MAX_VEIN,
        [10, 10, 10],
        1500,
        &|id| family(id) == Some((Kind::Ore, base.to_string())),
        &mut |_| {},
    )
}

/// What a player must do for the Excavator's extra blocks to break.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// Hold a tool named `NAME`.
    Name,
    /// Hold a tool named `NAME` and sneak.
    Sneak,
    /// Hold the right tool: no name, no sneaking. For testing.
    Always,
}

impl Mode {
    fn word(self) -> &'static str {
        match self {
            Mode::Name => "name",
            Mode::Sneak => "sneak",
            Mode::Always => "always",
        }
    }
    fn parse(text: &str) -> Option<Mode> {
        [Mode::Name, Mode::Sneak, Mode::Always].into_iter().find(|m| m.word() == text)
    }
}

/// The part of a command that says when it may run, for a tool class.
fn condition(mode: Mode, class: Class) -> String {
    let tool = class.tool();
    match mode {
        Mode::Name => format!("if items entity @s weapon.mainhand {tool}[minecraft:custom_name=\"{NAME}\"]"),
        Mode::Sneak => format!(
            "if score @s pr_sd matches 1.. if items entity @s weapon.mainhand {tool}[minecraft:custom_name=\"{NAME}\"]"
        ),
        Mode::Always => format!("if items entity @s weapon.mainhand {tool}"),
    }
}

/// The commands that break the blocks `cells` with the right tool, and drop everything they give
/// at `at`, the block the player broke. The drops go through the tool, so Fortune and Silk Touch count.
fn breaking(when: &str, cells: &[P], at: P) -> Vec<String> {
    let mut lines = Vec::new();
    for [x, y, z] in cells {
        // The middle of the block the player broke.
        let (dx, dy, dz) = (at[0], at[1], at[2]);
        lines.push(format!("execute {when} run loot spawn {dx}.5 {dy}.5 {dz}.5 mine {x} {y} {z} mainhand"));
        lines.push(format!("execute {when} run setblock {x} {y} {z} minecraft:air"));
    }
    lines
}

#[derive(Clone)]
struct Config {
    /// The Excavator.
    excavator: bool,
    vein: bool,
    trees: bool,
    mode: Mode,
    /// What the last break did, for `/sneakminer status`.
    last: String,
}

impl Config {
    fn new() -> Self {
        Config { excavator: true, vein: true, trees: true, mode: Mode::Name, last: "no block broken yet".into() }
    }
}

fn word(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

struct SneakMiner {
    ready: bool,
    players: HashMap<String, Config>,
    /// Commands waiting to be sent, with the player they run as.
    queue: VecDeque<(String, String)>,
}

impl ServerMod for SneakMiner {
    fn init() -> Result<(Self, Registration), String> {
        let command = Registration::new().command_with(
            "sneakminer",
            [Argument::word("action").optional(), Argument::word("value").optional()],
        );
        Ok((
            SneakMiner { ready: false, players: HashMap::new(), queue: VecDeque::new() },
            command.on_tick().on_blocks(),
        ))
    }

    fn tick(&mut self, _tick: u64) {
        if !self.ready {
            // The objectives may already exist (the world was used before): that error does not matter.
            for line in SETUP {
                let _ = server_commands::run(line, None, OP);
            }
        }
        // The commands need a player online, so this fails until one joins; then it keeps working.
        self.ready = server_commands::run(EACH_TICK[0], None, OP).is_ok();
        for line in &EACH_TICK[1..] {
            let _ = server_commands::run(line, None, OP);
        }
        for _ in 0..PER_TICK {
            let Some((player, line)) = self.queue.pop_front() else {
                break;
            };
            let _ = server_commands::run(&line, Some(player.as_str()), OP);
        }
    }

    fn command(&mut self, player: &Player, _name: &str, args: &Args) -> Result<Option<String>, String> {
        let ready = self.ready;
        let cfg = self.players.entry(player.id.clone()).or_insert_with(Config::new);
        match args.string("action").unwrap_or("") {
            "vein" => {
                cfg.vein = !cfg.vein;
                Ok(Some(format!("Vein miner: {}", word(cfg.vein))))
            }
            "trees" => {
                cfg.trees = !cfg.trees;
                Ok(Some(format!("Tree felling: {}", word(cfg.trees))))
            }
            "mode" => match args.string("value").and_then(Mode::parse) {
                Some(mode) => {
                    cfg.mode = mode;
                    Ok(Some(format!("Excavator mode: {}", mode.word())))
                }
                None => Err("Modes: name (a tool named EXCAVATOR), sneak (named tool and sneaking), always (any right tool)".into()),
            },
            "status" => Ok(Some(format!(
                "Excavator {} (mode {}), vein miner {}, tree felling {}, sneak check {}. Last break: {}",
                word(cfg.excavator),
                cfg.mode.word(),
                word(cfg.vein),
                word(cfg.trees),
                if ready { "ready" } else { "not ready" },
                cfg.last
            ))),
            _ => {
                cfg.excavator = !cfg.excavator;
                Ok(Some(format!("Excavator: {}", word(cfg.excavator))))
            }
        }
    }

    fn block_broken(&mut self, player: &Player, pos: BlockPos, state: &str) {
        let ready = self.ready;
        let cfg = self.players.entry(player.id.clone()).or_insert_with(Config::new);
        if player.game_mode == players::GameMode::Creative || player.game_mode == players::GameMode::Spectator {
            cfg.last = "ignored, creative or spectator mode".into();
            return;
        }
        let id = block_id(state);
        let dimension = &player.dimension;
        let get = |p: P| world::get_block(dimension, p[0], p[1], p[2]);
        let start = [pos.x, pos.y, pos.z];
        let family = family(id);

        // Trees and veins need no name: only the right tool in hand.
        let (cells, when, what) = match &family {
            Some((Kind::Log, base)) if cfg.trees => {
                let logs = tree(&get, start, base);
                (logs, "if items entity @s weapon.mainhand #minecraft:axes".to_string(), "tree")
            }
            Some((Kind::Ore, base)) if cfg.vein => {
                let ore = vein(&get, start, base);
                (ore, "if items entity @s weapon.mainhand #minecraft:pickaxes".to_string(), "vein")
            }
            _ => {
                if !cfg.excavator {
                    cfg.last = "ignored, the Excavator is off".into();
                    return;
                }
                if cfg.mode == Mode::Sneak && !ready {
                    cfg.last = "ignored, the sneak check is not ready (try mode name)".into();
                    return;
                }
                let Some(class) = class_of(id) else {
                    cfg.last = format!("ignored, {id} is not a block this mod handles");
                    return;
                };
                let same = grow(&get, start, MAX_EXTRA, [8, 8, 8], 1500, &|b| b == id, &mut |_| {});
                (same, condition(cfg.mode, class), "excavator")
            }
        };
        let lines = breaking(&when, &cells, start);
        let room = MAX_QUEUE.saturating_sub(self.queue.len());
        let queued = lines.len().min(room);
        for line in lines.into_iter().take(room) {
            self.queue.push_back((player.id.clone(), line));
        }
        if let Some(cfg) = self.players.get_mut(&player.id) {
            cfg.last = format!("{what} of {id}: {} blocks, {queued} commands queued", cells.len());
        }
    }
}

horizon_mod_sdk::export_server_mod!(SneakMiner);

#[cfg(test)]
mod tests {
    use super::*;

    fn world(blocks: &[(P, &str)]) -> impl Fn(P) -> Option<String> {
        let map: HashMap<P, String> = blocks.iter().map(|(p, s)| (*p, s.to_string())).collect();
        move |p| Some(map.get(&p).cloned().unwrap_or_else(|| "minecraft:air".into()))
    }

    #[test]
    fn blocks_belong_to_the_right_tool() {
        assert_eq!(class_of("minecraft:oak_log"), Some(Class::Axe));
        assert_eq!(class_of("minecraft:iron_ore"), Some(Class::Pickaxe));
        assert_eq!(class_of("minecraft:sandstone"), Some(Class::Pickaxe));
        assert_eq!(class_of("minecraft:dirt"), Some(Class::Shovel));
        assert_eq!(class_of("minecraft:pumpkin_stem"), None);
        assert_eq!(class_of("minecraft:obsidian"), None);
        assert_eq!(family("minecraft:deepslate_iron_ore"), family("minecraft:iron_ore"));
        assert_eq!(family("minecraft:stripped_oak_log"), family("minecraft:oak_log"));
    }

    #[test]
    fn a_big_tree_comes_down_whole() {
        // A 2x2 trunk 40 high: 160 logs, far past 64, with leaves the tree grew by itself.
        let mut blocks: Vec<(P, &str)> = Vec::new();
        for x in 0..2 {
            for z in 0..2 {
                for y in 0..40 {
                    blocks.push(([x, y, z], "minecraft:dark_oak_log[axis=y]"));
                }
            }
        }
        blocks.push(([2, 39, 0], "minecraft:dark_oak_leaves[distance=1,persistent=false]"));
        let get = world(&blocks);
        // The broken block is not counted: it is already gone.
        assert_eq!(tree(&get, [0, 0, 0], "dark_oak").len(), 159);
    }

    #[test]
    fn a_log_house_stays_up() {
        let blocks: Vec<(P, &str)> = (0..10).map(|y| ([0, y, 0], "minecraft:oak_log[axis=y]")).collect();
        let get = world(&blocks);
        assert!(tree(&get, [0, 0, 0], "oak").is_empty());
        // Leaves a player placed do not make it a tree either.
        let mut with_placed = blocks.clone();
        with_placed.push(([1, 5, 0], "minecraft:oak_leaves[distance=1,persistent=true]"));
        assert!(tree(&world(&with_placed), [0, 0, 0], "oak").is_empty());
    }

    #[test]
    fn a_vein_takes_its_own_ore_only() {
        let blocks = [
            ([1, 0, 0], "minecraft:iron_ore"),
            ([2, 0, 0], "minecraft:deepslate_iron_ore"),
            ([3, 0, 0], "minecraft:coal_ore"),
            ([0, 1, 0], "minecraft:iron_ore"),
        ];
        let get = world(&blocks);
        assert_eq!(vein(&get, [0, 0, 0], "iron").len(), 3);
    }

    #[test]
    fn takes_at_most_63_of_the_same_block() {
        let blocks: Vec<(P, &str)> = (0..20)
            .flat_map(|x| (0..20).flat_map(move |y| (0..20).map(move |z| ([x, y, z], "minecraft:stone"))))
            .collect();
        let get = world(&blocks);
        let found = grow(&get, [10, 10, 10], MAX_EXTRA, [8, 8, 8], 1500, &|b| b == "minecraft:stone", &mut |_| {});
        assert_eq!(found.len(), MAX_EXTRA);
    }

    #[test]
    fn each_mode_asks_for_the_right_things() {
        let name = condition(Mode::Name, Class::Pickaxe);
        assert!(name.contains("#minecraft:pickaxes[minecraft:custom_name=\"EXCAVATOR\"]"));
        assert!(!name.contains("pr_sd"));
        assert!(condition(Mode::Sneak, Class::Axe).contains("pr_sd matches 1.."));
        let always = condition(Mode::Always, Class::Shovel);
        assert!(!always.contains("custom_name") && !always.contains("pr_sd"));
        assert_eq!(Mode::parse("sneak"), Some(Mode::Sneak));
    }

    #[test]
    fn every_drop_lands_where_the_player_broke_a_block() {
        let lines = breaking("if x", &[[5, 6, 7], [5, 7, 7]], [1, 2, 3]);
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("loot spawn 1.5 2.5 3.5 mine 5 6 7 mainhand"));
        assert!(lines[1].ends_with("setblock 5 6 7 minecraft:air"));
        assert!(lines[2].contains("loot spawn 1.5 2.5 3.5 mine 5 7 7 mainhand"));
    }
}
