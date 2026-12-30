use super::Dummy;
use mod_api::{ActionOutcome, ClipBlock, ClipFluid, Hand, HostBlockStates, HostTransaction, ItemStack, MobCategory, PlayerAction, PlayerRef, ServerHost, Text};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode { #[default] Idle, Attack, Fish, Mine }
impl Mode {
    pub fn name(self) -> &'static str {
        match self { Self::Idle => "待机", Self::Attack => "自动攻击", Self::Fish => "自动钓鱼", Self::Mine => "自动挖掘" }
    }
}
#[derive(Clone, Default)]
pub struct Behavior {
    pub mode: Mode,
    pub gear: Option<(u32, Option<ItemStack>)>,
    pub cooldown: u32,
    pub cast_age: u32,
    pub target: Option<[i32;3]>,
    pub progress: f32,
    pub state: Option<mod_api::BlockState>,
    pub pitch: f32,
    pub equipped: bool,
}
fn tell(host: &mut dyn ServerHost, owner: u128, msg: &str) {
    if let Some(p) = host.player(owner) { let _ = p.tell(host, Text::literal(msg)); }
}
pub fn slot(host: &dyn ServerHost, p: PlayerRef, n: u32) -> Option<ItemStack> {
    p.inventory_slots(host)?.into_iter().find(|(i,_)| *i == n).map(|(_,s)| s)
}
pub fn allowed(host: &dyn ServerHost, stack: &ItemStack) -> bool {
    let id = stack.item().id(host);
    stack.count() == 1 && (id == "minecraft:fishing_rod" || ["_sword","_axe","_pickaxe","_shovel","_hoe"].iter().any(|s| id.ends_with(s)))
}
fn is_rod(host: &dyn ServerHost, p: PlayerRef) -> bool {
    slot(host,p,0).is_some_and(|s| s.item().id(host) == "minecraft:fishing_rod")
}
pub fn set_mode(d: &mut Dummy, mode: Mode) {
    d.behavior.mode = mode;
    d.behavior.cooldown = 0;
    d.behavior.target = None;
    d.behavior.state = None;
    d.behavior.progress = 0.0;
}
fn eye(pos: [f64;3]) -> [f64;3] { [pos[0],pos[1]+1.62,pos[2]] }
fn ray(eye: [f64;3], yaw:f32, pitch:f32, reach:f64) -> [f64;3] {
    let (y,p) = (f64::from(yaw).to_radians(), f64::from(pitch).to_radians());
    [eye[0]-y.sin()*p.cos()*reach,eye[1]-p.sin()*reach,eye[2]+y.cos()*p.cos()*reach]
}
fn dist2(a:[f64;3], b:[f64;3])->f64 { (0..3).map(|i| (a[i]-b[i]).powi(2)).sum() }
fn facing(from:[f64;3], to:[f64;3])->[f32;2] {
    let [x,y,z] = std::array::from_fn(|i|to[i]-from[i]);
    [(-x).atan2(z).to_degrees() as f32, (-y).atan2((x*x+z*z).sqrt()).to_degrees() as f32]
}
fn rotate(host:&mut dyn ServerHost,d:&Dummy,p:PlayerRef,yaw:f32,pitch:f32) {
    if p.entity().rotation(host)!=Some([yaw,pitch]) {let _ = p.entity().set_rotation(host,yaw,pitch);}
    if let Some(body)=host.entity(d.entity_id) && body.rotation(host)!=Some([yaw,pitch]) { let _ = body.set_rotation(host,yaw,pitch); }
}
pub fn tick(host:&mut dyn ServerHost,d:&mut Dummy) {
    if d.behavior.mode==Mode::Idle && d.behavior.gear.is_none() && d.behavior.cast_age==0 {return;}
    let Some(p)=d.spawn_anchor else { return };
    if !super::anchor_acknowledged(host,p) || !d.level.in_place(host) { return; }
    let Some(pos)=p.entity().position(host) else { return };
    if p.level(host)!=Some(d.level) {return;}
    let fishing = p.profile(host).and_then(|profile| profile.properties.into_iter()
        .find(|prop|prop.name=="nclr:anchor_fishing_state").map(|prop|prop.value));
    // A cast is tied to its original rod; reel it before switching mode or equipment.
    if d.behavior.cast_age != 0 && (d.behavior.mode != Mode::Fish || d.behavior.gear.is_some()) {
        if fishing.as_deref()==Some("cast") && is_rod(host,p) { let _ = p.perform_action(host,PlayerAction::UseItem{hand:Hand::Main}); }
        d.behavior.cast_age=0;
    }
    if let Some((n,expected))=d.behavior.gear.take() {
        let result = (|| {
            let owner=host.player(d.owner)?;
            let a=owner.inventory_slots(host)?;
            let b=p.inventory_slots(host)?;
            let original=a.into_iter().find(|(i,_)|*i==n).map(|(_,s)|s);
            let held=b.into_iter().find(|(i,_)|*i==0).map(|(_,s)|s);
            if original!=expected || original.as_ref().is_some_and(|s|!allowed(host,s)) {return None;}
            let equipped=original.is_some();
            host.transaction(|h,_| {
                owner.set_inventory_slot(h,n,held)?;
                p.set_inventory_slot(h,0,original)?;
                Ok::<_,mod_api::PlayerDataRefusal>(())
            }).ok()?;
            Some(equipped)
        })();
        match result {
            Some(equipped)=>{d.behavior.equipped=equipped; tell(host,d.owner,"工具交换成功。");}
            None=>tell(host,d.owner,"工具交换未完成，物品未转移。"),
        }
        set_mode(d,Mode::Idle);
        return;
    }
    if let Some(inv)=p.inventory_slots(host) { d.behavior.equipped=inv.iter().any(|(i,_)|*i==0); }
    if d.behavior.mode==Mode::Idle {return;}
    if p.selected_slot(host)!=Some(0) && !p.set_selected_slot(host,0) {return;}
    if d.behavior.cooldown>0 {d.behavior.cooldown-=1;return;}
    let origin=eye(pos);
    match d.behavior.mode {
        Mode::Idle=>{},
        Mode::Attack=>{
            d.behavior.cooldown=9;
            let min=std::array::from_fn(|i|pos[i]-3.0);
            let max=std::array::from_fn(|i|pos[i]+3.0);
            let Some(entities)=d.level.entities_in(host,min,max) else {return};
            let mut best=None;
            for e in entities {
                if e.kind(host).and_then(|k|k.category(host))!=Some(MobCategory::Monster) || e.is_alive(host)!=Some(true) {continue;}
                let Some(mut aim)=e.position(host) else {continue};
                aim[1]+=0.8;
                let distance=dist2(origin,aim);
                if distance>9.0 || best.as_ref().is_some_and(|(_,_,r)|*r<=distance) {continue;}
                if !d.level.clip(host,origin,aim,ClipBlock::Collider,ClipFluid::None).is_some_and(|h|h.miss) {continue;}
                best=Some((e,aim,distance));
            }
            if let Some((target,aim,_))=best {
                let [yaw,pitch]=facing(origin,aim);
                rotate(host,d,p,yaw,pitch);
                let _=p.set_attack_strength_ticker(host,20);
                let _=p.perform_action(host,PlayerAction::Attack{target});
                d.behavior.cooldown=29;
            }
        }
        Mode::Fish=>{
            let Some(status)=fishing else {
                set_mode(d,Mode::Idle);
                tell(host,d.owner,"当前 NCLR 本体未开放假人自动钓鱼；需要安装支持假人鱼漂更新的新版。");
                return;
            };
            if !is_rod(host,p) {set_mode(d,Mode::Idle);tell(host,d.owner,"自动钓鱼需要先交给假人钓鱼竿。");return;}
            if status=="idle" {
                rotate(host,d,p,d.yaw,d.behavior.pitch);
                match p.perform_action(host,PlayerAction::UseItem{hand:Hand::Main}) {
                    Ok(ActionOutcome::Consumed)=>{d.behavior.cast_age=1;d.behavior.cooldown=19;}
                    _=>d.behavior.cooldown=39,
                }
            } else if status=="cast" {
                d.behavior.cast_age+=1;
                if d.behavior.cast_age>=1800 {
                    let _=p.perform_action(host,PlayerAction::UseItem{hand:Hand::Main});
                    d.behavior.cast_age=0;set_mode(d,Mode::Idle);
                    tell(host,d.owner,"钓鱼超时：请检查水域及朝向。");
                }
            }
        }
        Mode::Mine=>{
            rotate(host,d,p,d.yaw,d.behavior.pitch);
            let Some(hit)=d.level.clip(host,origin,ray(origin,d.yaw,d.behavior.pitch,4.0),ClipBlock::Outline,ClipFluid::None) else {return};
            if hit.miss || hit.world_border {d.behavior.progress=0.0;return;}
            let block=*d.behavior.target.get_or_insert(hit.block);
            if hit.block!=block {d.behavior.progress=0.0;return;}
            let Some(state)=d.level.block_state(host,block) else {return};
            let Some(hardness)=host.block_states().destroy_speed(state) else {return};
            if hardness<0.0 || host.block_states().has_block_entity(state)!=Some(false) {set_mode(d,Mode::Idle);tell(host,d.owner,"已停止：目标不可挖掘或包含方块实体。");return;}
            if d.behavior.state!=Some(state) {d.behavior.state=Some(state);d.behavior.progress=0.0;}
            let tool=slot(host,p,0);
            if tool.is_none() {set_mode(d,Mode::Idle);tell(host,d.owner,"自动挖掘已暂停，请交给假人合适的工具。");return;}
            // Conservative base mining speed, no simulated haste or efficiency bonus.
            let Some(speed)=d.level.block_break_speed(host,block,tool.as_ref()) else {return};
            let correct=p.has_correct_tool_for_drops(host,state).unwrap_or(false);
            if !correct {set_mode(d,Mode::Idle);tell(host,d.owner,"工具不适合目标方块，自动挖掘已暂停。");return;}
            d.behavior.progress+=if hardness==0.0 {1.0} else {speed/hardness/if correct {30.0} else {100.0}};
            if d.behavior.progress>=1.0 {
                let _=p.perform_action(host,PlayerAction::BreakBlock{pos:block});
                d.behavior.progress=0.0;
                d.behavior.cooldown=9;
            }
        }
    }
}
