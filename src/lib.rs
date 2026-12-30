use mod_api::{
    Command, CommandArgumentValue, CommandSource, EntityInteractEvent, Flow, Hand, HostSide,
    Hooks, Identifier, InteractionResult, ItemStack, MenuClickedEvent, MenuReplace,
    RegisterCommandsEvent, Registrar, RegistrationContext, RunModCommandEvent, ServerChatEvent,
    ServerHost, ServerTickEvent, ServerTickPhase, Tag, Text,
};
use std::collections::HashMap;
use std::sync::Mutex;
mod travel;
mod behavior;
use behavior::Mode;
use travel::{Tracker, Step, at_destination};

const MENU_ROWS: u8 = 2;
const MENU_SLOTS: usize = (MENU_ROWS as usize) * 9;
const SPAWN_DISTANCE: f64 = 2.0;
const CHUNK_REFRESH_TICKS: u32 = 200;
const CHUNK_RETRY_TICKS: u32 = 20;
const DUMMY_DESCRIPTION: &str = "区块假人（右键管理）";

#[derive(Clone)]
struct Dummy {
    serial: u32,
    entity_id: u32,
    body_uuid: Option<u128>,
    spawn_anchor: Option<mod_api::PlayerRef>,
    anchor_retry_cd: u32,
    anchor_unsupported: bool,
    name: String,
    owner: u128,
    level: mod_api::LevelRef,
    anchor_chunk: [i32; 2],
    anchor_pos: [f64; 3],
    yaw: f32,
    radius: i32,
    refresh_cd: u32,
    applied_radius: i32,
    forced_chunks: Vec<[i32; 2]>,
    protected_chunks: Vec<[i32; 2]>,
    forced_initialized: bool,
    behavior: behavior::Behavior,
}

struct PendingTeleport {
    dummy: Dummy,
    tracker: Tracker,
}

struct State {
    next_seq: u32,
    dummies: Vec<Dummy>,
    menu_targets: HashMap<u128, u32>,
    renaming: HashMap<u128, u32>,
    pending_teleports: HashMap<u128, PendingTeleport>,
    pending_anchor_removals: Vec<mod_api::PlayerRef>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            next_seq: 0,
            dummies: Vec::new(),
            menu_targets: HashMap::new(),
            renaming: HashMap::new(),
            pending_teleports: HashMap::new(),
            pending_anchor_removals: Vec::new(),
        }
    }
}

#[derive(Default)]
struct ChunkDummy {
    state: Mutex<State>,
}

fn chunk_of(pos: [f64; 3]) -> [i32; 2] {
    [
        (pos[0].floor() as i32).div_euclid(16),
        (pos[2].floor() as i32).div_euclid(16),
    ]
}

fn front_spawn_pos(pos: [f64; 3], yaw_degrees: f32) -> [f64; 3] {
    let yaw = f64::from(yaw_degrees).to_radians();
    [
        pos[0] - yaw.sin() * SPAWN_DISTANCE,
        pos[1],
        pos[2] + yaw.cos() * SPAWN_DISTANCE,
    ]
}

fn uuid_to_ints(uuid: u128) -> Vec<i32> {
    vec![
        (uuid >> 96) as i32,
        (uuid >> 64) as i32,
        (uuid >> 32) as i32,
        uuid as i32,
    ]
}

fn mannequin_profile_nbt(uuid: u128) -> Tag {
    Tag::compound([("id", Tag::IntArray(uuid_to_ints(uuid)))])
}

fn spawn_visual_body(
    host: &mut dyn ServerHost,
    level: mod_api::LevelRef,
    pos: [f64; 3],
    yaw: f32,
    owner_uuid: u128,
    name: &str,
) -> Option<u32> {
    use horizon_core::nbt::JavaString;

    let dimension = level.dimension_id().to_string();
    let mut nbt = horizon_core::nbt::Compound::new();
    nbt.insert(
        JavaString::from("profile"),
        mannequin_profile_nbt(owner_uuid),
    );
    nbt.insert(
        JavaString::from("description"),
        Tag::compound([(
            JavaString::from("text"),
            Tag::String(JavaString::from(DUMMY_DESCRIPTION)),
        )]),
    );
    nbt.insert(JavaString::from("hide_description"), Tag::Byte(0));
    nbt.insert(JavaString::from("immovable"), Tag::Byte(0));
    nbt.insert(
        JavaString::from("pose"),
        Tag::String(JavaString::from("standing")),
    );

    let id = host.summon(&dimension, "minecraft:mannequin", pos, nbt)?;
    let visual = host.entity(id)?;
    let _ = visual.teleport_to(host, pos, Some([yaw, 0.0]));
    let _ = visual.set_custom_name(host, Some(Text::literal(name)));
    visual.set_custom_name_visible(host, true);
    Some(id)
}

fn set_dummy_name(host: &mut dyn ServerHost, dummy: &Dummy) {
    if let Some(entity) = host.entity(dummy.entity_id) {
        let _ = entity.set_custom_name(host, Some(Text::literal(&dummy.name)));
        entity.set_custom_name_visible(host, true);
    }
}

fn default_name(seq: u32, existing: &[Dummy]) -> String {
    let candidate = if seq == 0 {
        "player".to_owned()
    } else {
        format!("player{seq}")
    };

    let occupied = |value: &str| {
        existing
            .iter()
            .any(|dummy| dummy.name.eq_ignore_ascii_case(value))
    };

    if !occupied(&candidate) {
        return candidate;
    }

    let mut extra = seq.saturating_add(1);
    loop {
        let fallback = format!("player{extra}");
        if !occupied(&fallback) {
            return fallback;
        }
        extra = extra.saturating_add(1);
    }
}

fn valid_rename(name: &str) -> bool {
    let char_count = name.chars().count();
    if !(1..=32).contains(&char_count) {
        return false;
    }

    !name
        .chars()
        .any(|c| c.is_whitespace() || !(c.is_alphanumeric() || c == '_' || c == '-'))
}

fn pt_command(name: &str) -> String {
    format!("/pt {name}")
}

// Resolve the target dimension afresh; a parked level is not evidence that
// the player or the dummy disappeared.
fn current_dummy_level(host: &dyn ServerHost, dummy: &Dummy) -> Option<mod_api::LevelRef> {
    let level = host.level(dummy.level.dimension_id())?;
    (level == dummy.level).then_some(level)
}

fn set_chunk_forced(
    host: &mut dyn ServerHost,
    level: mod_api::LevelRef,
    chunk: [i32; 2],
    forced: bool,
) -> bool {
    let Some(chunk_ref) = level.chunk_ref(host, chunk) else { return false; };
    if chunk_ref.forced(host) != Some(forced) {
        let _ = chunk_ref.set_forced(host, forced);
    }
    chunk_ref.forced(host) == Some(forced)
}

fn try_teleport(host: &mut dyn ServerHost, player: mod_api::PlayerRef, dummy: &Dummy) {
    // Refresh only tracked chunks; the engine opens a parked dimension
    // when processing a cross-level teleport.
    if dummy.forced_chunks.contains(&dummy.anchor_chunk) {
        if let Some(level) = current_dummy_level(host, dummy) {
            let _ = set_chunk_forced(host, level, dummy.anchor_chunk, true);
        }
    }
    let entity = player.entity();
    let dimension = dummy.level.dimension_id();
    if player.level(host).is_some_and(|level| level.dimension_id() == dimension) {
        let _ = entity.teleport_to(host, dummy.anchor_pos, None);
    } else {
        let _ = entity.teleport_to_level(host, dimension, dummy.anchor_pos, None);
    }
}

fn queue_teleport(module: &ChunkDummy, host: &mut dyn ServerHost, player: mod_api::PlayerRef, dummy: &Dummy) {
    let mut pending = PendingTeleport { dummy: dummy.clone(), tracker: Tracker::default() };
    // Make the first request in the acting player's command/menu context.
    try_teleport(host, player, dummy);
    pending.tracker.sent();
    module.state.lock().unwrap().pending_teleports.insert(player.uuid(), pending);
}

fn tick_teleports(module: &ChunkDummy, host: &mut dyn ServerHost) {
    let mut pending = {
        let mut state = module.state.lock().unwrap();
        std::mem::take(&mut state.pending_teleports)
    };
    pending.retain(|uuid, trip| {
        let active = module.state.lock().unwrap().dummies.iter()
            .any(|d| d.serial == trip.dummy.serial && d.level.epoch() == trip.dummy.level.epoch());
        if !active { return false; }
        let player = host.player(*uuid);
        let level = player.and_then(|p| p.level(host));
        // Never make a delayed transfer into a different saved world.
        if level.is_some_and(|l| l.epoch() != trip.dummy.level.epoch()) { return false; }
        let arrived = player.zip(level).is_some_and(|(p, l)| {
            p.entity().position(host).is_some_and(|pos|
                at_destination(l.dimension_id() == trip.dummy.level.dimension_id(), pos, trip.dummy.anchor_pos))
        });
        match trip.tracker.tick(arrived, player.is_some() && level.is_some()) {
            Step::Arrived => {
                if let Some(p) = player {
                    let _ = p.tell(host, Text::literal(format!("已传送到 {}。", trip.dummy.name)));
                }
                false
            }
            Step::Failed => {
                if let Some(p) = player {
                    let _ = p.tell(host, Text::literal(format!("传送到 {} 未完成：维度或区块暂不可用，请重试 /pt。", trip.dummy.name)));
                }
                false
            }
            Step::Retry => {
                if let Some(p) = player {
                    try_teleport(host, p, &trip.dummy);
                    trip.tracker.sent();
                }
                true
            }
            Step::Wait => true,
        }
    });
    let mut state = module.state.lock().unwrap();
    // A newly requested trip always takes precedence over an older retry.
    for (uuid, trip) in pending { state.pending_teleports.entry(uuid).or_insert(trip); }
}

fn release_chunks(host: &mut dyn ServerHost, dummy: &Dummy) {
    for chunk in &dummy.forced_chunks {
        if !dummy.protected_chunks.contains(chunk) {
            set_chunk_forced(host, dummy.level, *chunk, false);
        }
    }
}

fn remove_dummy(module: &ChunkDummy, host: &mut dyn ServerHost, dummy: &Dummy) {
    // Menu hooks may run while a guest's state is borrowed by the engine.
    // Removal is retried only in the unborrowed global server tick.
    if let Some(anchor) = dummy.spawn_anchor {
        module.state.lock().unwrap().pending_anchor_removals.push(anchor);
    }
    release_chunks(host, dummy);
    if let Some(entity) = host.entity(dummy.entity_id) {
        let _ = entity.discard(host);
    }
}

fn desired_chunks(anchor: [i32; 2], radius: i32) -> Vec<[i32; 2]> {
    let radius = radius.clamp(0, 8);
    let mut chunks = Vec::with_capacity(((radius * 2 + 1).pow(2)) as usize);
    for dx in -radius..=radius {
        for dz in -radius..=radius {
            chunks.push([anchor[0] + dx, anchor[1] + dz]);
        }
    }
    chunks
}

// Stable private identity separate from the display body and the owner's UUID.
fn anchor_profile(dummy: &Dummy) -> mod_api::GameProfile {
    let uuid = dummy.owner.rotate_left(31)
        ^ 0x4e43_4c52_4344_414e_4348_4f52_0000_0000u128
        ^ u128::from(dummy.serial);
    mod_api::GameProfile::new(
        uuid,
        format!("cd_{:08x}", dummy.serial),
        vec![mod_api::ProfileProperty::new("nclr:spawn_anchor".into(), "hidden-v1".into(), None),
             mod_api::ProfileProperty::new("nclr:anchor_auto_fishing".into(), "v1".into(), None)],
    )
}

fn anchor_acknowledged(host: &dyn ServerHost, anchor: mod_api::PlayerRef) -> bool {
    anchor.profile(host).is_some_and(|p| p.properties.iter().any(|v|
        v.name == "nclr:spawn_anchor_active" && v.value == "hidden-v1"))
}

fn tick_spawn_anchor(host: &mut dyn ServerHost, dummy: &mut Dummy) {
    if dummy.anchor_unsupported {
        if let Some(anchor) = dummy.spawn_anchor {
            if anchor.is_fake(host) != Some(true) || anchor.remove_fake(host) {
                dummy.spawn_anchor = None;
            }
        }
        return;
    }
    dummy.anchor_retry_cd = dummy.anchor_retry_cd.saturating_sub(1);
    if dummy.anchor_retry_cd != 0 { return; }
    dummy.anchor_retry_cd = CHUNK_RETRY_TICKS;
    if let Some(anchor) = dummy.spawn_anchor {
        if anchor_acknowledged(host, anchor) || dummy.behavior.equipped { return; }
        // An unavailable/dead anchor must be removed before a replacement is made.
        if anchor.is_fake(host) == Some(true) && !anchor.remove_fake(host) { return; }
        dummy.spawn_anchor = None;
    }
    if !dummy.forced_chunks.contains(&dummy.anchor_chunk) { return; }
    let profile = anchor_profile(dummy);
    let Some(anchor) = host.fake_player_shown(dummy.level, &profile, dummy.anchor_pos) else { return; };
    // Older NCLR builds can make a visible fake but don't understand this flag.
    // Do not leave a second body or claim the farm works on that engine.
    if !anchor_acknowledged(host, anchor) {
        if !anchor.remove_fake(host) { dummy.spawn_anchor = Some(anchor); }
        dummy.anchor_unsupported = true;
        if let Some(owner) = host.player(dummy.owner) {
            let _ = owner.tell(host, Text::literal("本体未支持生存刷怪锚点，请升级 NCLR；区块加载仍然有效。"));
        }
        return;
    }
    dummy.spawn_anchor = Some(anchor);
    if let Some(owner) = host.player(dummy.owner) {
        let _ = owner.tell(host, Text::literal(format!("{} 已启用原版刷怪锚点。", dummy.name)));
    }
}

fn tick_anchor_removals(module: &ChunkDummy, host: &mut dyn ServerHost) {
    let mut queue = {
        let mut state = module.state.lock().unwrap();
        std::mem::take(&mut state.pending_anchor_removals)
    };
    queue.retain(|p| p.is_fake(host) == Some(true) && !p.remove_fake(host));
    module.state.lock().unwrap().pending_anchor_removals.extend(queue);
}

fn tick_dummy(host: &mut dyn ServerHost, dummy: &mut Dummy) {
    let Some(level) = current_dummy_level(host, dummy) else { return; };
    dummy.level = level;
    dummy.refresh_cd = dummy.refresh_cd.saturating_sub(1);

    if !dummy.forced_initialized {
        let Some(protected) = level.forced_chunks(host) else { return; };
        dummy.protected_chunks = protected;
        dummy.forced_initialized = true;
    }

    let desired = desired_chunks(dummy.anchor_chunk, dummy.radius);
    let changed = dummy.applied_radius != dummy.radius;
    // Do not mark an unavailable chunk as loaded, and do not spin up hundreds
    // of failed calls every server tick. The next interval retries failures.
    if changed || dummy.refresh_cd == 0 {
        let mut confirmed = Vec::new();
        for chunk in &dummy.forced_chunks {
            if !desired.contains(chunk) && !dummy.protected_chunks.contains(chunk)
                && !set_chunk_forced(host, level, *chunk, false) {
                confirmed.push(*chunk);
            }
        }
        for chunk in &desired {
            if set_chunk_forced(host, level, *chunk, true) { confirmed.push(*chunk); }
        }
        let ready = confirmed == desired;
        dummy.forced_chunks = confirmed;
        dummy.applied_radius = dummy.radius;
        dummy.refresh_cd = if ready { CHUNK_REFRESH_TICKS } else { CHUNK_RETRY_TICKS };
    }

    // Host creation is safe here (global tick, including an open parked level).
    tick_spawn_anchor(host, dummy);

    // The host entity lookup and summon only see the level currently in place.
    // Do not mistake a parked Nether/Overworld for a missing mannequin.
    if !level.in_place(host) { return; }
    let Some(anchor) = level.chunk_ref(host, dummy.anchor_chunk) else { return; };
    if !anchor.loaded(host) { return; }
    let current = host.entity(dummy.entity_id).filter(|e| e.level(host) == Some(level));
    if current.is_some() { return; }
    if let Some(uuid) = dummy.body_uuid {
        if let Some(body) = level.entity_by_uuid(host, mod_api::EntityUuid(uuid)) {
            dummy.entity_id = body.id();
            return;
        }
    }
    if let Some(new_id) = spawn_visual_body(host, level, dummy.anchor_pos, dummy.yaw, dummy.owner, &dummy.name) {
        dummy.entity_id = new_id;
        dummy.body_uuid = host.entity(new_id).and_then(|body| body.uuid(host));
    }
}

fn json_component_text(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!(r#"{{"text":"{escaped}"}}"#)
}

fn gui_icon(
    host: &mut dyn ServerHost,
    item: &str,
    name: String,
    count: u8,
) -> Option<ItemStack> {
    let identifier = Identifier::parse(&format!("minecraft:{item}")).ok()?;
    let key = host.item_key(&identifier)?;
    let mut stack = ItemStack::new(key, count.clamp(1, 64) as u32)?;
    let mut components = std::collections::BTreeMap::new();
    components.insert(
        horizon_core::nbt::JavaString::from("minecraft:custom_name"),
        Tag::String(horizon_core::nbt::JavaString::from(
            json_component_text(&name).as_str(),
        )),
    );
    let _ = stack.set_components(components);
    Some(stack)
}

fn build_menu_items(host: &mut dyn ServerHost, dummy: &Dummy) -> Vec<Option<ItemStack>> {
    let mut items = vec![None; MENU_SLOTS];

    items[0] = gui_icon(
        host,
        "respawn_anchor",
        if dummy.anchor_unsupported { "区块常驻：需新版 NCLR 才能刷怪" }
        else if dummy.spawn_anchor.is_some() { "区块常驻＋原版刷怪锚点" }
        else { "区块常驻：等待刷怪锚点" }.into(),
        1,
    );
    items[1] = gui_icon(
        host,
        "name_tag",
        format!("改名字（当前：{}）", dummy.name),
        1,
    );
    items[2] = gui_icon(host, "red_stained_glass_pane", "加载半径 -1".into(), 1);
    items[3] = gui_icon(
        host,
        "ender_pearl",
        format!("{}｜半径 {} 区块", dummy.name, dummy.radius),
        1,
    );
    items[4] = gui_icon(host, "green_stained_glass_pane", "加载半径 +1".into(), 1);
    items[6] = gui_icon(host, "barrier", "收回假人并释放区块".into(), 1);
    items[7] = gui_icon(
        host,
        "ender_pearl",
        format!("传送到此假人（{}）", pt_command(&dummy.name)),
        1,
    );
    items[8] = gui_icon(host, "oak_door", "关闭界面".into(), 1);

    items[9] = gui_icon(host, "clock", format!("待机｜当前：{}",dummy.behavior.mode.name()), 1);
    items[10] = gui_icon(host, "iron_sword", "自动攻击（3 格内敌对生物）".into(), 1);
    items[11] = gui_icon(host, "fishing_rod", "自动钓鱼（需要鱼竿及本体支持）".into(), 1);
    items[12] = gui_icon(host, "iron_pickaxe", "自动挖掘（固定准星位置）".into(), 1);
    items[13] = gui_icon(host, "chest", "交换手持工具（空手取回）".into(), 1);
    items[14] = gui_icon(host, "compass", "设为玩家当前朝向；重新定位挖掘".into(), 1);
    items
}

fn open_management_menu(
    host: &mut dyn ServerHost,
    player: mod_api::PlayerRef,
    dummy: &Dummy,
) {
    let items = build_menu_items(host, dummy);
    let _ = host.open_menu(
        player.uuid(),
        MENU_ROWS,
        Text::literal(format!("{} 管理", dummy.name)),
        items,
        MenuReplace::InPlace,
    );
}

fn handle_add(
    module: &ChunkDummy,
    host: &mut dyn ServerHost,
    player: mod_api::PlayerRef,
) -> String {
    let owner = player.uuid();
    let Some(level) = player.level(host) else {
        return "暂时读不到玩家维度。".to_owned();
    };
    let Some(pos) = player.entity().position(host) else {
        return "暂时读不到玩家坐标。".to_owned();
    };
    let yaw = player
        .entity()
        .rotation(host)
        .unwrap_or([0.0, 0.0])[0];

    let (name, serial) = {
        let mut state = module.state.lock().unwrap();
        let serial = state.next_seq;
        let name = default_name(serial, &state.dummies);
        state.next_seq = state.next_seq.saturating_add(1);
        (name, serial)
    };

    let spawn_pos = front_spawn_pos(pos, yaw);
    let facing = (yaw + 180.0).rem_euclid(360.0);
    let anchor_chunk = chunk_of(spawn_pos);
    let Some(protected_chunks) = level.forced_chunks(host) else {
        return "目标区块状态暂不可读，请稍后重试。".to_owned();
    };
    if !set_chunk_forced(host, level, anchor_chunk, true) {
        return "假人所在区块强加载失败，请稍后重试。".to_owned();
    }
    let Some(entity_id) = spawn_visual_body(host, level, spawn_pos, facing, owner, &name) else {
        if !protected_chunks.contains(&anchor_chunk) { let _ = set_chunk_forced(host, level, anchor_chunk, false); }
        return "假人实体生成失败，请查看日志。".to_owned();
    };
    let body_uuid = host.entity(entity_id).and_then(|body| body.uuid(host));
    let dummy = Dummy {
        serial,
        entity_id,
        body_uuid,
        spawn_anchor: None,
        anchor_retry_cd: 0,
        anchor_unsupported: false,
        name: name.clone(),
        owner,
        level,
        anchor_chunk,
        anchor_pos: spawn_pos,
        yaw: facing,
        radius: 2,
        refresh_cd: 0,
        applied_radius: -1,
        forced_chunks: vec![anchor_chunk],
        protected_chunks,
        forced_initialized: true,
        behavior: Default::default(),
    };

    {
        let mut state = module.state.lock().unwrap();
        state.dummies.push(dummy);
    }

    let command = pt_command(&name);
    let _ = player.tell(
        host,
        Text::literal(format!(
            "假人 {name} 已生成在面前。\n传送：{command}\n右键模型可调整半径、改名或直接传送。\n等待引擎确认刷怪锚点（需要新版 NCLR）。"
        )),
    );

    format!(
        "已生成 {name}：{:.1}, {:.1}, {:.1}",
        spawn_pos[0], spawn_pos[1], spawn_pos[2]
    )
}

fn handle_pt(
    module: &ChunkDummy,
    host: &mut dyn ServerHost,
    player: mod_api::PlayerRef,
    event: &RunModCommandEvent<'_>,
) -> String {
    let Some(CommandArgumentValue::String(input)) = event.command.argument("name") else {
        return "用法：/pt <假人名字>".to_owned();
    };
    let name = input.trim();

    let dummy = {
        let state = module.state.lock().unwrap();
        state
            .dummies
            .iter()
            .find(|dummy| dummy.name.eq_ignore_ascii_case(name))
            .cloned()
    };

    let Some(dummy) = dummy else {
        return format!("找不到名为 {name} 的假人。");
    };

    queue_teleport(module, host, player, &dummy);
    format!("正在传送到 {}，等待服务器确认。", dummy.name)
}

fn handle_menu_click(
    module: &ChunkDummy,
    host: &mut dyn ServerHost,
    event: &MenuClickedEvent,
) {
    let slot = event.slot;
    if !(0..MENU_SLOTS as i32).contains(&slot) {
        return;
    }
    let slot = slot as usize;
    let player_uuid = event.uuid;

    let mut close = false;
    let mut message = String::new();
    let mut refresh_dummy: Option<Dummy> = None;
    let mut removed: Option<Dummy> = None;
    let mut teleport: Option<Dummy> = None;

    {
        let mut state = module.state.lock().unwrap();
        let Some(&entity_id) = state.menu_targets.get(&player_uuid) else {
            return;
        };
        let Some(index) = state
            .dummies
            .iter()
            .position(|dummy| dummy.entity_id == entity_id)
        else {
            state.menu_targets.remove(&player_uuid);
            return;
        };

        if matches!(slot, 1|2|4|6|9..=14) && state.dummies[index].owner != player_uuid {
            return;
        }
        match slot {
            0 => {
                message =
                    "使用原版 forceload 保持区块加载；刷怪仍受原版玩家距离限制。".to_owned();
                refresh_dummy = Some(state.dummies[index].clone());
            }
            1 => {
                let id = state.dummies[index].entity_id;
                state.renaming.insert(player_uuid, id);
                state.menu_targets.remove(&player_uuid);
                close = true;
                message =
                    "请在聊天栏输入新名字（不含空格，1-32 字符）；输入 cancel 取消。".to_owned();
            }
            2 => {
                let dummy = &mut state.dummies[index];
                dummy.radius = (dummy.radius - 1).clamp(0, 8);
                message = format!("{} 加载半径：{}", dummy.name, dummy.radius);
                refresh_dummy = Some(dummy.clone());
            }
            4 => {
                let dummy = &mut state.dummies[index];
                dummy.radius = (dummy.radius + 1).clamp(0, 8);
                message = format!("{} 加载半径：{}", dummy.name, dummy.radius);
                refresh_dummy = Some(dummy.clone());
            }
            6 if state.dummies[index].behavior.equipped || state.dummies[index].behavior.gear.is_some() => {
                message = "请先空手点击工具交换，取回假人的工具。".into();
            }
            6 => {
                let dummy = state.dummies.remove(index);
                state.menu_targets.remove(&player_uuid);
                state.renaming.remove(&player_uuid);
                close = true;
                message = format!("正在收回 {} 并释放本 Mod 添加的区块。", dummy.name);
                removed = Some(dummy);
            }
            7 => {
                let dummy = state.dummies[index].clone();
                state.menu_targets.remove(&player_uuid);
                close = true;
                message = format!("正在传送到 {}。", dummy.name);
                teleport = Some(dummy);
            }
            8 => {
                state.menu_targets.remove(&player_uuid);
                close = true;
            }
            9..=12 => {
                let d = &mut state.dummies[index];
                let mode = [Mode::Idle,Mode::Attack,Mode::Fish,Mode::Mine][slot-9];
                if slot==12 && d.behavior.pitch.abs()<1.0 { d.behavior.pitch=15.0; }
                behavior::set_mode(d,mode);
                message = format!("{}：{}",d.name,mode.name());
                refresh_dummy=Some(d.clone());
            }
            13 => {
                let d=&mut state.dummies[index];
                if d.spawn_anchor.is_some() && let Some(player)=host.player(player_uuid)
                    && let Some(n)=player.selected_slot(host).filter(|n|*n<9)
                    && let Some(inv)=player.inventory_slots(host) {
                    let stack=inv.into_iter().find(|(i,_)|*i==n as u32).map(|(_,s)|s);
                    if stack.as_ref().is_none_or(|s|behavior::allowed(host,s)) {
                        d.behavior.gear=Some((n as u32,stack));
                        message="将于下一刻交换工具，暂勿移动手中物品。退出世界前请取回工具。".into();
                    } else {message="只接受单件剑、斧、镐、铲、锄或钓鱼竿。".into();}
                } else {message="刷怪锚点尚未准备好。".into();}
            }
            14 => {
                let d=&mut state.dummies[index];
                if let Some([yaw,pitch])=host.player(player_uuid).and_then(|p|p.entity().rotation(host)) {
                    d.yaw=yaw;d.behavior.pitch=pitch;
                    let mode=d.behavior.mode;
                    behavior::set_mode(d,mode);
                    message="已更新朝向及挖掘目标。".into();
                }
            }
            _ => {}
        }
    }

    if let Some(dummy) = removed {
        remove_dummy(module, host, &dummy);
    }

    if close { host.close_menu(event.uuid); }
    if let Some(player) = host.player(player_uuid) {
        if let Some(dummy) = teleport.as_ref() {
            queue_teleport(module, host, player, dummy);
        }
        if !message.is_empty() {
            let _ = player.action_bar(host, Text::literal(message));
        }
    }

    if !close && let Some(dummy) = refresh_dummy {
        let items = build_menu_items(host, &dummy);
        let _ = host.menu_set_items(event.uuid, event.window, items);
    }
}

fn handle_chat(
    module: &ChunkDummy,
    host: &mut dyn ServerHost,
    event: &mut ServerChatEvent<'_>,
) -> Flow {
    let player_uuid = event.player;
    let target = {
        let state = module.state.lock().unwrap();
        state.renaming.get(&player_uuid).copied()
    };
    let Some(entity_id) = target else {
        return Flow::Continue;
    };

    event.cancelled = true;
    let input = event.raw_text.trim();

    if input.eq_ignore_ascii_case("cancel") {
        {
            let mut state = module.state.lock().unwrap();
            state.renaming.remove(&player_uuid);
        }
        if let Some(player) = host.player(player_uuid) {
            let _ = player.action_bar(host, Text::literal("已取消改名。"));
        }
        return Flow::Cancel;
    }

    if !valid_rename(input) {
        if let Some(player) = host.player(player_uuid) {
            let _ = player.action_bar(
                host,
                Text::literal("名字无效：仅支持中英文、数字、_、-，长度 1-32，不能含空格。"),
            );
        }
        return Flow::Cancel;
    }

    let duplicate = {
        let state = module.state.lock().unwrap();
        state
            .dummies
            .iter()
            .any(|dummy| dummy.entity_id != entity_id && dummy.name.eq_ignore_ascii_case(input))
    };
    if duplicate {
        if let Some(player) = host.player(player_uuid) {
            let _ = player.action_bar(host, Text::literal("已有同名假人，请换一个名字。"));
        }
        return Flow::Cancel;
    }

    let renamed = {
        let mut state = module.state.lock().unwrap();
        state.renaming.remove(&player_uuid);
        state
            .dummies
            .iter_mut()
            .find(|dummy| dummy.entity_id == entity_id)
            .map(|dummy| {
                dummy.name = input.to_owned();
                dummy.clone()
            })
    };

    let Some(dummy) = renamed else {
        if let Some(player) = host.player(player_uuid) {
            let _ = player.action_bar(host, Text::literal("目标假人已不存在。"));
        }
        return Flow::Cancel;
    };

    set_dummy_name(host, &dummy);
    if let Some(player) = host.player(player_uuid) {
        let command = pt_command(&dummy.name);
        let _ = player.tell(
            host,
            Text::literal(format!("已改名为 {}。\n传送：{command}", dummy.name)),
        );
    }

    Flow::Cancel
}

#[mod_api::horizon_mod]
impl Hooks for ChunkDummy {
    fn register(&self, _registrar: &mut dyn Registrar, _context: &RegistrationContext) {}

    fn register_commands(
        &self,
        _host: &mut dyn ServerHost,
        event: &mut RegisterCommandsEvent<'_>,
    ) {
        event.commands.push(Command::new("player add"));
        event.commands.push(Command::new("pt <name:text>"));
        event.commands.push(Command::new("player aim <name:text>"));
    }

    fn run_mod_command(
        &self,
        host: &mut dyn ServerHost,
        event: &mut RunModCommandEvent<'_>,
    ) -> Flow {
        let literals = &event.command.literals;

        if literals.first().map(String::as_str) == Some("pt") {
            let message = match event.source {
                CommandSource::Player { player, .. } => handle_pt(self, host, *player, event),
                _ => "请在游戏内以玩家身份执行 /pt。".to_owned(),
            };
            let _ = host.commands().feedback(Text::literal(message));
            return Flow::Cancel;
        }

        if literals.len() == 2 && literals[0] == "player" && literals[1] == "aim" {
            let message = (|| {
                let CommandSource::Player { player, .. } = event.source else { return None };
                let CommandArgumentValue::String(name) = event.command.argument("name")? else { return None };
                let [yaw,pitch] = player.entity().rotation(host)?;
                let mut state=self.state.lock().unwrap();
                let d=state.dummies.iter_mut().find(|d|d.owner==player.uuid() && d.name.eq_ignore_ascii_case(name.trim()))?;
                d.yaw=yaw;d.behavior.pitch=pitch;
                let mode=d.behavior.mode;
                behavior::set_mode(d,mode);
                Some(format!("{} 已更新朝向。",d.name))
            })().unwrap_or_else(||"用法：/player aim <自己的假人名称>。".into());
            let _=host.commands().feedback(Text::literal(message));
            return Flow::Cancel;
        }

        let is_add = literals.len() == 2
            && literals[0] == "player"
            && literals[1] == "add";
        if !is_add {
            return Flow::Continue;
        }

        let message = match event.source {
            CommandSource::Player { player, .. } => handle_add(self, host, *player),
            _ => "请在游戏内以玩家身份执行 /player add。".to_owned(),
        };
        let _ = host.commands().feedback(Text::literal(message));
        Flow::Cancel
    }

    fn server_chat(
        &self,
        host: &mut dyn ServerHost,
        event: &mut ServerChatEvent<'_>,
    ) -> Flow {
        handle_chat(self, host, event)
    }

    fn entity_interact(
        &self,
        host: HostSide<'_>,
        event: &mut EntityInteractEvent<'_>,
    ) -> Option<InteractionResult> {
        let HostSide::Server(server) = host else {
            return None;
        };
        if event.hand != Hand::Main {
            return None;
        }

        let clicked_id = event.entity as u32;
        let player = server.players().acting_player()?;
        let player_uuid = player.uuid();

        let dummy = {
            let mut state = self.state.lock().unwrap();
            let Some(index) = state
                .dummies
                .iter()
                .position(|dummy| dummy.entity_id == clicked_id)
            else {
                return None;
            };
            state.menu_targets.insert(player_uuid, clicked_id);
            state.dummies[index].clone()
        };

        open_management_menu(server, player, &dummy);
        Some(InteractionResult::SuccessServer)
    }

    fn menu_clicked(&self, host: &mut dyn ServerHost, event: &mut MenuClickedEvent) {
        handle_menu_click(self, host, event);
    }

    fn server_tick(&self, host: &mut dyn ServerHost, event: &mut ServerTickEvent) {
        if !matches!(
            event.phase,
            ServerTickPhase::ServerTickEnd {
                world_running: true
            }
        ) {
            return;
        }

        let mut dummies = {
            let mut state = self.state.lock().unwrap();
            std::mem::take(&mut state.dummies)
        };

        for dummy in &mut dummies {
            tick_dummy(host, dummy);
            behavior::tick(host,dummy);
        }

        {
            let mut state = self.state.lock().unwrap();
            state.dummies = dummies;
        }
        tick_anchor_removals(self, host);
        tick_teleports(self, host);
    }
}
