use mod_api::{
    Command, CommandArgumentValue, CommandSource, EntityInteractEvent, Flow, Hand, HostSide,
    Hooks, Identifier, InteractionResult, ItemStack, MenuClickedEvent, MenuReplace,
    RegisterCommandsEvent, Registrar, RegistrationContext, RunModCommandEvent, ServerChatEvent,
    ServerHost, ServerTickEvent, ServerTickPhase, Tag, Text,
};
use std::collections::HashMap;
use std::sync::Mutex;

const MENU_ROWS: u8 = 1;
const MENU_SLOTS: usize = (MENU_ROWS as usize) * 9;
const SPAWN_DISTANCE: f64 = 2.0;
const CHUNK_REFRESH_TICKS: u32 = 200;
const DUMMY_DESCRIPTION: &str = "区块假人（右键管理）";

#[derive(Clone)]
struct Dummy {
    entity_id: u32,
    name: String,
    owner: u128,
    level: mod_api::LevelRef,
    anchor_chunk: [i32; 2],
    anchor_pos: [f64; 3],
    yaw: f32,
    radius: i32,
    refresh_cd: u32,
    forced_chunks: Vec<[i32; 2]>,
    protected_chunks: Vec<[i32; 2]>,
    forced_initialized: bool,
}

struct State {
    next_seq: u32,
    dummies: Vec<Dummy>,
    menu_targets: HashMap<u128, u32>,
    renaming: HashMap<u128, u32>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            next_seq: 0,
            dummies: Vec::new(),
            menu_targets: HashMap::new(),
            renaming: HashMap::new(),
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

fn teleport_to_dummy(
    host: &mut dyn ServerHost,
    player: mod_api::PlayerRef,
    dummy: &Dummy,
) -> bool {
    let entity = player.entity();
    let dimension = dummy.level.dimension_id().to_string();
    let same_dimension = player.level(host).is_some_and(|level| level == dummy.level);

    if same_dimension {
        entity.teleport_to(host, dummy.anchor_pos, None)
    } else {
        entity.teleport_to_level(host, &dimension, dummy.anchor_pos, None)
    }
}

fn set_chunk_forced(
    host: &mut dyn ServerHost,
    level: mod_api::LevelRef,
    chunk: [i32; 2],
    forced: bool,
) {
    if let Some(chunk_ref) = level.chunk_ref(host, chunk) {
        chunk_ref.set_forced(host, forced);
    }
}

fn release_chunks(host: &mut dyn ServerHost, dummy: &Dummy) {
    for chunk in &dummy.forced_chunks {
        if !dummy.protected_chunks.contains(chunk) {
            set_chunk_forced(host, dummy.level, *chunk, false);
        }
    }
}

fn remove_dummy(host: &mut dyn ServerHost, dummy: &Dummy) {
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

fn tick_dummy(host: &mut dyn ServerHost, dummy: &mut Dummy) {
    dummy.refresh_cd = dummy.refresh_cd.saturating_sub(1);

    if host.entity(dummy.entity_id).is_none() {
        if let Some(new_id) = spawn_visual_body(
            host,
            dummy.level,
            dummy.anchor_pos,
            dummy.yaw,
            dummy.owner,
            &dummy.name,
        ) {
            dummy.entity_id = new_id;
        }
    }

    if !dummy.forced_initialized {
        dummy.protected_chunks = dummy.level.forced_chunks(host).unwrap_or_default();
        dummy.forced_initialized = true;
    }

    let desired = desired_chunks(dummy.anchor_chunk, dummy.radius);
    let changed = dummy.forced_chunks != desired;

    if changed || dummy.refresh_cd == 0 {
        if changed {
            for chunk in &dummy.forced_chunks {
                if !desired.contains(chunk) && !dummy.protected_chunks.contains(chunk) {
                    set_chunk_forced(host, dummy.level, *chunk, false);
                }
            }
        }

        for chunk in &desired {
            set_chunk_forced(host, dummy.level, *chunk, true);
        }

        dummy.forced_chunks = desired;
        dummy.refresh_cd = CHUNK_REFRESH_TICKS;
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
        "区块常驻：原版 forceload".into(),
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

    let (name, next_seq) = {
        let mut state = module.state.lock().unwrap();
        let name = default_name(state.next_seq, &state.dummies);
        state.next_seq = state.next_seq.saturating_add(1);
        (name, state.next_seq)
    };
    let _ = next_seq;

    let spawn_pos = front_spawn_pos(pos, yaw);
    let facing = (yaw + 180.0).rem_euclid(360.0);
    let Some(entity_id) = spawn_visual_body(host, level, spawn_pos, facing, owner, &name) else {
        return "假人实体生成失败，请查看日志。".to_owned();
    };

    let protected_chunks = level.forced_chunks(host).unwrap_or_default();
    let anchor_chunk = chunk_of(spawn_pos);
    let dummy = Dummy {
        entity_id,
        name: name.clone(),
        owner,
        level,
        anchor_chunk,
        anchor_pos: spawn_pos,
        yaw: facing,
        radius: 2,
        refresh_cd: 0,
        forced_chunks: Vec::new(),
        protected_chunks,
        forced_initialized: true,
    };

    {
        let mut state = module.state.lock().unwrap();
        state.dummies.push(dummy);
    }

    let command = pt_command(&name);
    let _ = player.tell(
        host,
        Text::literal(format!(
            "假人 {name} 已生成在面前。\n传送：{command}\n右键模型可调整半径、改名或直接传送。"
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

    if teleport_to_dummy(host, player, &dummy) {
        format!("已传送到 {}。", dummy.name)
    } else {
        format!("传送到 {} 失败：目标维度或位置当前不可用。", dummy.name)
    }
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
            _ => {}
        }
    }

    if let Some(dummy) = removed {
        remove_dummy(host, &dummy);
    }

    if let Some(player) = host.player(player_uuid) {
        if let Some(dummy) = teleport.as_ref() {
            if !teleport_to_dummy(host, player, dummy) {
                message = format!("传送到 {} 失败：目标维度或位置当前不可用。", dummy.name);
            }
        }
        if !message.is_empty() {
            let _ = player.action_bar(host, Text::literal(message));
        }
    }

    if close {
        host.close_menu(event.uuid);
    } else if let Some(dummy) = refresh_dummy {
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
        }

        let mut state = self.state.lock().unwrap();
        state.dummies = dummies;
    }
}
