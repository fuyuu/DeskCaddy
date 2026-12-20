//! 纯 Rust 状态转换：常驻布局（Base）与临时视图（Session）。
//!
//! 这里不出现窗口句柄、COM 接口和磁盘操作：
//! - [`Base`] 是需要持久化的常驻数据：常驻开关、各盒布局、分类与条目顺序、全局外观。
//! - [`Session`] 只在内存里保存手势隐藏与临时唤出视图，退出临时显示时整体丢弃。
//!
//! 显示优先级（架构约定）：
//! 1. 临时唤出中：每盒留在原屏幕和原位置，临时前置；
//! 2. 无临时唤出，常驻已开启且未手势隐藏：正常桌面层；
//! 3. 其余情况：撤销置顶并隐藏，保留快捷键和托盘。

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// 找回盒的固定名字：启动时发现无主条目时归入这个盒。
pub const RECOVERY_BOX_NAME: &str = "待找回";

/// 默认盒宽（DIP）。
pub const DEFAULT_WIDTH_DIP: i32 = 320;
/// 默认盒高（DIP）。
pub const DEFAULT_HEIGHT_DIP: i32 = 200;
/// 默认屏幕标识，任务 08 换成真实显示器标识。
pub const PRIMARY_SCREEN: &str = "primary";

/// 生成一个稳定 ID。盒子和条目都用它标识，改名、排序和跨盒移动只更新索引。
pub fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// 面板与盒窗共享的颜色方案。旧版配置缺少主题时保留深色。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Theme {
    #[default]
    Dark,
    Light,
    Glass,
}

/// 全局外观，所有收纳盒共用。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Appearance {
    /// 编辑面板是否同步盒子的底色透明度。
    #[serde(default)]
    pub follow: bool,
    /// 边框与图标底框分别控制，不向图标位图或文字传递透明度。
    #[serde(default = "default_border")]
    pub border_opacity: u8,
    #[serde(default = "default_tile")]
    pub tile_opacity: u8,
    /// 控制面板统一调整图标逻辑尺寸，旧配置保留原来的大图标。
    #[serde(default = "legacy_icon")]
    pub icon_dip: u8,
    #[serde(default)]
    pub theme: Theme,
    /// 背景不透明度百分比（0–100）。
    pub opacity: u8,
    /// 圆角半径（DIP）。
    pub radius_dip: f32,
    /// 是否使用磨砂玻璃背景。
    pub frosted: bool,
}

fn default_border() -> u8 {
    45
}
fn default_tile() -> u8 {
    25
}
fn legacy_icon() -> u8 {
    40
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            // 新配置优先使用浅色，旧配置缺失主题时仍由反序列化回退到深色。
            theme: Theme::Light,
            follow: false,
            icon_dip: 20,
            border_opacity: default_border(),
            tile_opacity: default_tile(),
            opacity: 55,
            radius_dip: 18.0,
            frosted: false,
        }
    }
}

#[test]
fn p10_style_limits() {
    // 即使绕过滑块，越界或非有限半径也不能进入配置。
    let mut base = Base::default();
    assert_eq!(base.appearance.opacity, 55);
    assert_eq!(base.appearance.radius_dip, 18.0);
    for radius in [-1.0, 41.0, f32::NAN, f32::INFINITY] {
        base.appearance.radius_dip = radius;
        assert!(base.validate().is_err());
    }
    base.appearance.radius_dip = 0.0;
    base.appearance.opacity = 101;
    assert!(base.validate().is_err());
}

/// 单个盒子的常驻布局。坐标是相对所在屏幕工作区左上角的 DIP。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    /// 所在屏幕标识。
    pub screen: String,
    /// 相对工作区左上角的水平位置（DIP）。
    pub x: i32,
    /// 相对工作区左上角的垂直位置（DIP）。
    pub y: i32,
    /// 宽度（DIP）。
    pub width: i32,
    /// 高度（DIP）。
    pub height: i32,
    /// 旧配置默认沿用矩形，切换形状保留两套尺寸。
    #[serde(default)]
    pub circular: bool,
    /// 圆形直径使用逻辑像素，跨屏时按显示器比例换算。
    #[serde(default = "default_diameter")]
    pub diameter: i32,
    /// 位置锁定：只限制手动移动，不影响折叠与内容操作。
    pub locked: bool,
    /// 是否折叠成窄标题栏。
    pub collapsed: bool,
}

// 初始直径与默认矩形等宽。
fn default_diameter() -> i32 {
    DEFAULT_WIDTH_DIP
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            screen: PRIMARY_SCREEN.to_string(),
            x: 120,
            y: 120,
            width: DEFAULT_WIDTH_DIP,
            height: DEFAULT_HEIGHT_DIP,
            circular: false,
            diameter: default_diameter(),
            locked: false,
            collapsed: false,
        }
    }
}

/// 旧盒延续快捷方式行为；映射只存路径，普通盒按独立 ID 管理实体。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Legacy,
    Mapped,
    Managed,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Target {
    Path(PathBuf),
    Stored {
        origin: PathBuf,
        identity: crate::links::Identity,
    },
}
/// 旧快捷方式没有 target，仍从 Items 读取。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Item {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Target>,
    /// 稀疏网格按行保存格号，旧数据及新导入的尾部条目自动顺延。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<usize>,
    /// 稳定 ID，跨改名与跨盒移动保持不变。
    pub id: String,
    /// 原始文件名（含扩展名）。
    pub name: String,
    /// 启动核对时发现磁盘实体缺失，界面上要标成异常。
    #[serde(default)]
    pub missing: bool,
}

impl Item {
    /// 新建一个条目。
    pub fn new(name: &str) -> Self {
        Self {
            id: id(),
            name: name.to_string(),
            missing: false,
            target: None,
            slot: None,
        }
    }
}

/// 一个收纳盒的常驻状态。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BoxState {
    /// 未自定义的旧盒继承原有全局尺寸。固定格数随图标大小调整盒窗。
    #[serde(default)]
    pub icon_dip: Option<u8>,
    #[serde(default)]
    pub classic: bool,
    #[serde(default)]
    pub fixed_grid: bool,
    // 单盒隐藏不影响其他盒、全局常驻或归档。
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub hide_title: bool,
    #[serde(default)]
    pub filenames: Option<bool>,
    #[serde(default)]
    pub alphabetical: bool,
    #[serde(default)]
    pub kind: Kind,
    #[serde(default)]
    pub archived: bool,
    /// 稳定 ID。
    pub id: String,
    /// 盒名，即分类名。
    pub name: String,
    /// 常驻布局。
    pub layout: Layout,
    /// 条目顺序，数组顺序即显示顺序。
    pub items: Vec<Item>,
}

/// 网格尺寸使用 DIP，固定容量校验和窗口绘制共用同一套尺寸。
pub(crate) const GRID_HEADER: i32 = 36;
pub(crate) fn grid_cell(icon: u8, labels: bool) -> (i32, i32) {
    let size = i32::from(icon);
    if labels {
        (size + 36, size + 38)
    } else {
        (size + 16, size + 16)
    }
}

impl BoxState {
    /// 固定矩形盒只接收完整格。自适应与圆形盒沿用原来的滚动布局。
    pub(crate) fn fixed_capacity(&self, global: u8) -> Option<usize> {
        if !self.fixed_grid || self.layout.circular {
            return None;
        }
        let icon = self.icon_dip.unwrap_or(global);
        let (w, h) = grid_cell(icon, self.filenames.unwrap_or(icon > 32));
        let header = if self.hide_title { 0 } else { GRID_HEADER };
        let cols = (self.layout.width.saturating_sub(16) / w).max(1);
        let rows = (self.layout.height.saturating_sub(header + 6) / h).max(1);
        Some(cols as usize * rows as usize)
    }

    /// 同盒交换不占新格；新增条目只能顺延到边界内的空格。无指定落点时优先填空。
    pub(crate) fn drop_slot(
        &self,
        global: u8,
        at: Option<usize>,
        same: bool,
    ) -> Result<Option<usize>> {
        let Some(limit) = self.fixed_capacity(global) else {
            return Ok(at);
        };
        let mut free = at.unwrap_or(0);
        if free >= limit {
            bail!("落点超出固定网格");
        }
        if same {
            return Ok(at);
        }
        if self.items.len() >= limit {
            bail!("固定网格已满，请增加行列或移出项目");
        }
        if self.alphabetical {
            return Ok(at);
        }
        let mut next = 0;
        for it in &self.items {
            let occupied = it.slot.unwrap_or(next);
            if occupied > free {
                break;
            }
            if occupied == free {
                free += 1;
            }
            next = occupied + 1;
        }
        if free >= limit {
            bail!("该位置没有可顺延的空格，请选择空位");
        }
        Ok(at.or(Some(free)))
    }
    /// 名称排序去掉旧空位，切回自由模式后可以重新拖放。
    pub(crate) fn sort_names(&mut self) {
        self.items.sort_by_cached_key(|it| it.name.to_lowercase());
        for it in &mut self.items {
            it.slot = None;
        }
    }
    /// 外部导入和跨盒拖入共用插入规则。仅顺延连续占用的格子，其余空隙保持不变。
    pub(crate) fn insert_at(&mut self, mut item: Item, at: Option<usize>) -> Result<()> {
        if self.alphabetical {
            self.items.push(item);
            self.sort_names();
            return Ok(());
        }
        let Some(slot) = at else {
            self.items.push(item);
            return Ok(());
        };
        if slot > 1_000_000 {
            bail!("插入位置超出范围");
        }
        let mut pos = 0;
        for it in &mut self.items {
            pos = *it.slot.get_or_insert(pos) + 1;
        }
        let index = self.items.partition_point(|i| i.slot < Some(slot));
        for (free, it) in (slot..).zip(&mut self.items[index..]) {
            if it.slot != Some(free) {
                break;
            }
            it.slot = Some(free + 1);
        }
        item.slot = Some(slot);
        self.items.insert(index, item);
        self.compact_slots();
        Ok(())
    }

    /// 连续布局省略格号，保持旧配置格式。
    fn compact_slots(&mut self) {
        if self
            .items
            .iter()
            .enumerate()
            .all(|(i, it)| it.slot == Some(i))
        {
            for it in &mut self.items {
                it.slot = None;
            }
        }
    }

    /// 新建一个空盒，布局取默认值。
    pub fn new(name: &str) -> Self {
        Self {
            id: id(),
            name: name.to_string(),
            layout: Layout::default(),
            kind: Kind::Legacy,
            icon_dip: None,
            classic: false,
            fixed_grid: false,
            hidden: false,
            hide_title: false,
            filenames: None,
            alphabetical: false,
            archived: false,
            items: Vec::new(),
        }
    }
}

/// 持久化稳定身份，绝不保存窗口句柄。插件使用独立枚举避免与盒 ID 冲突。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Member {
    Box(String),
    Clock,
    Meter,
    Note,
    Todo,
    Calendar,
    Pomodoro,
    Weather,
    Network,
    Battery,
    Disk,
    Clipboard,
    Countdown,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Magnets {
    pub groups: Vec<Vec<Member>>,
    /// 时钟、性能监控、便签、待办、日历、番茄钟、天气、网速监控、电池监控、磁盘监控、剪贴板、倒计时按屏幕标识及工作区相对 DIP 保存，盒子沿用原布局。
    #[serde(deserialize_with = "widget_slots", serialize_with = "save_positions")]
    pub positions: [Option<(String, i32, i32)>; 12],
}

impl Magnets {
    pub fn group(&self, member: &Member) -> Option<&Vec<Member>> {
        self.groups.iter().find(|group| group.contains(member))
    }

    /// 合并已有组合，保留组内排列顺序，每个成员只能属于一个组合。
    pub fn join(&mut self, a: Member, b: Member) {
        if a == b || self.group(&a).is_some_and(|g| g.contains(&b)) {
            return;
        }
        let mut take = |m| {
            self.groups
                .iter()
                .position(|g| g.contains(&m))
                .map(|i| self.groups.remove(i))
                .unwrap_or_else(|| vec![m])
        };
        let mut group = take(a);
        group.extend(take(b));
        self.groups.push(group);
    }

    /// 删除盒子或单独退出时，剩余成员不足两个自动解散。
    pub fn detach(&mut self, member: &Member) {
        self.groups.retain_mut(|group| {
            group.retain(|m| m != member);
            group.len() > 1
        });
    }
}

/// 场景只补充原有布局没有记录的显示属性，按稳定 ID 匹配盒子。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DesktopScene {
    pub opacity: [u8; 3],
    pub resident: bool,
    pub hidden: BTreeMap<String, bool>,
    #[serde(deserialize_with = "widget_slots", serialize_with = "save_positions")]
    pub positions: [Option<(String, i32, i32)>; 12],
    #[serde(deserialize_with = "widget_slots")]
    pub widgets: [WidgetScene; 12],
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct WidgetScene {
    pub enabled: bool,
    pub size: usize,
    pub opacity: usize,
}

/// 按最后一个独立位置保持旧版 JSON 长度，避免无关布局变化。
fn save_positions<S: serde::Serializer>(
    slots: &[Option<(String, i32, i32)>; 12],
    s: S,
) -> std::result::Result<S::Ok, S::Error> {
    slots[..if slots[11].is_some() {
        12
    } else if slots[10].is_some() {
        11
    } else if slots[9].is_some() {
        10
    } else if slots[8].is_some() {
        9
    } else if slots[7].is_some() {
        8
    } else if slots[6].is_some() {
        7
    } else if slots[5].is_some() {
        6
    } else if slots[4].is_some() {
        5
    } else if slots[3].is_some() {
        4
    } else if slots[2].is_some() {
        3
    } else {
        2
    }]
        .serialize(s)
}

/// 旧版场景和磁吸布局补上默认停用的插件。
fn widget_slots<'de, D, T>(d: D) -> std::result::Result<[T; 12], D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    let mut slots = Vec::<T>::deserialize(d)?;
    if matches!(slots.len(), 2..=11) {
        slots.resize_with(12, T::default);
    }
    slots
        .try_into()
        .map_err(|_| serde::de::Error::custom("组件数量无效"))
}

// 九槽旧布局补入空磁盘槽，原电池位置与新盘位可独立保存。
#[test]
fn disk_legacy_positions() {
    let mut layout: Magnets = serde_json::from_str(
        r#"{"groups":[],"positions":[null,null,null,null,null,null,null,null,["screen",1,2]]}"#,
    )
    .unwrap();
    assert_eq!(layout.positions[8], Some(("screen".into(), 1, 2)));
    assert!(layout.positions[9].is_none());
    layout.positions[9] = Some(("screen".into(), 3, 4));
    let saved = serde_json::to_string(&layout).unwrap();
    assert_eq!(serde_json::from_str::<Magnets>(&saved).unwrap(), layout);
}

// 八槽旧布局不改变网速位置，设置电池位置后再保存第九槽。
#[test]
fn battery_legacy_positions() {
    let mut layout: Magnets = serde_json::from_str(
        r#"{"groups":[],"positions":[null,null,null,null,null,null,null,["screen",1,2]]}"#,
    )
    .unwrap();
    assert_eq!(layout.positions[7], Some(("screen".into(), 1, 2)));
    assert!(layout.positions[8].is_none());
    layout.positions[8] = Some(("screen".into(), 3, 4));
    let saved = serde_json::to_string(&layout).unwrap();
    assert_eq!(serde_json::from_str::<Magnets>(&saved).unwrap(), layout);
}

// 七槽旧布局保留天气位置，新增网速位置可往返保存。
#[test]
fn network_legacy_positions() {
    let mut layout: Magnets = serde_json::from_str(
        r#"{"groups":[],"positions":[null,null,null,null,null,null,["screen",1,2]]}"#,
    )
    .unwrap();
    assert_eq!(layout.positions[6], Some(("screen".into(), 1, 2)));
    assert!(layout.positions[7].is_none());
    layout.positions[7] = Some(("screen".into(), 3, 4));
    let saved = serde_json::to_string(&layout).unwrap();
    assert_eq!(serde_json::from_str::<Magnets>(&saved).unwrap(), layout);
}

#[test]
fn sticky_note_legacy_slots() {
    let layout: Magnets =
        serde_json::from_str(r#"{"groups":[["Clock","Meter"]],"positions":[null,["screen",1,2]]}"#)
            .unwrap();
    assert_eq!(layout.positions[1], Some(("screen".into(), 1, 2)));
    assert!(layout.positions[2].is_none());
    let scene: DesktopScene = serde_json::from_str(r#"{"opacity":[1,2,3],"resident":true,"hidden":{},"positions":[null,null],"widgets":[{"enabled":true,"size":1,"opacity":2},{"enabled":false,"size":0,"opacity":0}]}"#).unwrap();
    assert!(scene.widgets[0].enabled);
    assert_eq!(scene.widgets[2], WidgetScene::default());
}

/// 需要持久化的常驻数据。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Base {
    #[serde(default)]
    pub magnets: Magnets,
    /// 全局手动布局锁独立于每个盒子的锁，不随布局预设或临时唤出切换。
    #[serde(default)]
    pub layout_locked: bool,
    /// 只存盒 ID 和常驻位置，不回滚文件、归档或临时唤出状态。
    #[serde(default)]
    pub layouts: [Option<BTreeMap<String, Layout>>; 3],
    /// 缺少扩展数据时仍只还原旧档的布局。
    #[serde(default)]
    pub scenes: [Option<DesktopScene>; 3],
    /// 全局鼠标手势须主动开启，旧配置默认不监听。
    #[serde(default)]
    pub desktop_gesture: bool,
    #[serde(default)]
    pub search_on_summon: bool,
    /// 桌面常驻开关，关闭时盒子默认隐藏，快捷键仍可用。
    pub resident: bool,
    /// 唤出组合键；旧版配置缺少字段时沿用首版默认组合。
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
    /// 全部收纳盒。
    pub boxes: Vec<BoxState>,
    /// 全局外观。
    pub appearance: Appearance,
    /// 外部备份目录；未指定时使用当前环境的默认备份目录。
    pub backup: Option<PathBuf>,
}

fn default_hotkey() -> String {
    "Ctrl+Alt+Space".into()
}

impl Default for Base {
    fn default() -> Self {
        Self {
            scenes: Default::default(),
            layouts: Default::default(),
            layout_locked: false,
            magnets: Default::default(),
            resident: true,
            desktop_gesture: false,
            search_on_summon: false,
            hotkey: default_hotkey(),
            boxes: vec![BoxState::new("常用")],
            appearance: Appearance::default(),
            backup: None,
        }
    }
}

/// 启动软件的结果，决定临时显示是保留还是还原。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Launch {
    /// 启动失败：保留当前界面并提示原因。
    Failed,
    /// 启动成功：结束临时显示。
    Succeeded,
    /// 用户取消：结束临时显示。
    Cancelled,
}

/// 一个盒子当前应该怎么显示。
#[derive(Clone, Debug, PartialEq)]
pub enum Shown {
    /// 临时前置，使用临时视图里的布局。
    Temporary(Layout),
    /// 正常桌面层，普通应用可覆盖。
    Resident,
    /// 撤销置顶并隐藏。
    Hidden,
}

/// 一次临时唤出：令牌加每个盒的临时布局。
#[derive(Clone, Debug)]
struct Summon {
    /// 本轮唤出的令牌，用来忽略上一轮的迟到结果。
    token: u64,
    /// 每盒的临时布局，退出时整体丢弃。
    overlays: BTreeMap<String, Layout>,
}

/// 只在内存中保存的会话状态。
#[derive(Clone, Debug, Default)]
pub struct Session {
    /// 双击桌面空白后的手势隐藏。
    gesture_hidden: bool,
    /// 当前临时唤出；没有唤出时为 None。
    summon: Option<Summon>,
    /// 令牌计数器，每轮唤出递增。
    next_token: u64,
}

impl Session {
    /// 新建会话：没有手势隐藏，也没有临时唤出。
    pub fn new() -> Self {
        Self {
            gesture_hidden: false,
            summon: None,
            next_token: 0,
        }
    }

    /// 当前是否处于手势隐藏。
    pub fn gesture_hidden(&self) -> bool {
        self.gesture_hidden
    }

    /// 当前是否处于临时唤出。
    pub fn summoning(&self) -> bool {
        self.summon.is_some()
    }

    /// 启动操作记录本轮令牌，结果返回时据此排除迟到的事件。
    pub fn summon_token(&self) -> Option<u64> {
        self.summon.as_ref().map(|summon| summon.token)
    }

    /// 快捷键唤出：从当前布局派生覆盖层，返回本轮令牌。
    ///
    /// 每盒都留在原屏幕和原位置，折叠状态也沿用常驻布局，
    /// 因此唤出不会改动 `Base`。
    pub fn summon(&mut self, base: &Base) -> u64 {
        self.next_token += 1;
        let token = self.next_token;
        let overlays = base
            .boxes
            .iter()
            .map(|state| (state.id.clone(), state.layout.clone()))
            .collect();
        self.summon = Some(Summon { token, overlays });
        token
    }

    /// 再次按快捷键或按 Esc：丢弃临时布局。返回是否确实处于唤出中。
    pub fn dismiss(&mut self) -> bool {
        self.summon.take().is_some()
    }

    /// 启动结果。返回 false 表示结果已过期被忽略。
    ///
    /// 启动失败保留当前界面；成功或取消则丢弃临时布局，逐盒还原。
    pub fn launch(&mut self, token: u64, outcome: Launch) -> bool {
        let Some(summon) = &self.summon else {
            // 没有临时显示，迟到的结果无处可作用。
            return false;
        };
        if summon.token != token {
            // 上一轮的迟到结果，忽略。
            return false;
        }
        match outcome {
            Launch::Failed => {}
            Launch::Succeeded | Launch::Cancelled => self.summon = None,
        }
        true
    }

    /// 某个盒子当前应该怎么显示。
    pub fn shown(&self, base: &Base, id: &str) -> Option<Shown> {
        let state = base.box_by_id(id)?;
        if state.archived || state.hidden {
            return Some(Shown::Hidden);
        }
        if let Some(summon) = &self.summon {
            // 临时唤出中：所有盒都在原位临时前置，布局取覆盖层。
            let layout = summon
                .overlays
                .get(id)
                .cloned()
                .unwrap_or_else(|| state.layout.clone());
            return Some(Shown::Temporary(layout));
        }
        if base.resident && !self.gesture_hidden {
            Some(Shown::Resident)
        } else {
            Some(Shown::Hidden)
        }
    }

    /// 移动盒子：临时唤出期间只改临时布局，普通模式写回 Base。
    ///
    /// 位置锁定只限制手动移动，折叠与内容操作不受影响。
    pub fn move_box(&mut self, base: &mut Base, id: &str, x: i32, y: i32) -> Result<()> {
        if base.layout_locked {
            bail!("桌面布局已锁定");
        }
        if let Some(summon) = &mut self.summon {
            let overlay = summon.overlays.get_mut(id).context("盒子不在临时视图中")?;
            if overlay.locked {
                bail!("位置已锁定，不能手动移动");
            }
            overlay.x = x;
            overlay.y = y;
            return Ok(());
        }
        let state = base.box_mut(id).context("盒子不存在")?;
        if state.layout.locked {
            bail!("位置已锁定，不能手动移动");
        }
        state.layout.x = x;
        state.layout.y = y;
        Ok(())
    }

    /// 移动盒子并记录它落在哪块屏幕：临时唤出期间只改临时布局，普通模式写回 Base。
    ///
    /// 位置锁定只限制手动移动，折叠与内容操作不受影响。
    pub fn move_box_to(
        &mut self,
        base: &mut Base,
        id: &str,
        screen: &str,
        x: i32,
        y: i32,
    ) -> Result<()> {
        if base.layout_locked {
            bail!("桌面布局已锁定");
        }
        if let Some(summon) = &mut self.summon {
            let overlay = summon.overlays.get_mut(id).context("盒子不在临时视图中")?;
            if overlay.locked {
                bail!("位置已锁定，不能手动移动");
            }
            overlay.screen = screen.to_string();
            overlay.x = x;
            overlay.y = y;
            return Ok(());
        }
        let state = base.box_mut(id).context("盒子不存在")?;
        if state.layout.locked {
            bail!("位置已锁定，不能手动移动");
        }
        state.layout.screen = screen.to_string();
        state.layout.x = x;
        state.layout.y = y;
        Ok(())
    }

    /// 外形和尺寸是明确的设置，临时唤出时只同步这些字段，保留临时位置与折叠状态。
    pub(crate) fn set_size(&mut self, base: &mut Base, id: &str, update: impl Fn(&mut Layout)) {
        if let Some(state) = base.box_mut(id) {
            update(&mut state.layout);
            if let Some(overlay) = self.summon.as_mut().and_then(|s| s.overlays.get_mut(id)) {
                update(overlay);
            }
        }
    }

    /// 锁定或解锁某个盒子的位置。锁定是明确的用户设置，任何显示状态下都写回 Base。
    pub fn set_locked(&mut self, base: &mut Base, id: &str, locked: bool) -> Result<()> {
        let state = base.box_mut(id).context("盒子不存在")?;
        state.layout.locked = locked;
        // 临时视图里的布局同步更新，避免收回前后表现不一致。
        if let Some(summon) = &mut self.summon
            && let Some(overlay) = summon.overlays.get_mut(id)
        {
            overlay.locked = locked;
        }
        Ok(())
    }

    /// 切换折叠：临时唤出期间只改临时布局，普通模式写回 Base。返回切换后的折叠状态。
    pub fn toggle_collapsed(&mut self, base: &mut Base, id: &str) -> Result<bool> {
        if let Some(summon) = &mut self.summon {
            let overlay = summon.overlays.get_mut(id).context("盒子不在临时视图中")?;
            overlay.collapsed = !overlay.collapsed;
            return Ok(overlay.collapsed);
        }
        let state = base.box_mut(id).context("盒子不存在")?;
        state.layout.collapsed = !state.layout.collapsed;
        Ok(state.layout.collapsed)
    }

    /// 监听和消费通知共用判定，避免切换模式后消费旧手势。
    pub fn accepts_gesture(&self, base: &Base) -> bool {
        base.desktop_gesture && base.resident && !self.summoning()
    }

    pub fn desktop_click(&mut self, base: &Base) -> bool {
        self.accepts_gesture(base) && self.toggle_gesture()
    }

    /// 关闭设置时即使处于临时前置，也清除下层的手势隐藏。
    pub fn clear_gesture(&mut self) {
        self.gesture_hidden = false;
    }

    /// 双击桌面空白切换手势隐藏。临时唤出期间屏蔽，返回 false。
    ///
    /// 唤出期间若允许切换，收回时会把用户没预期的隐藏状态带到桌面上。
    pub fn toggle_gesture(&mut self) -> bool {
        if self.summon.is_some() {
            return false;
        }
        self.gesture_hidden = !self.gesture_hidden;
        true
    }
}

impl Base {
    /// 按 ID 找盒子。
    pub fn box_by_id(&self, id: &str) -> Option<&BoxState> {
        self.boxes.iter().find(|state| state.id == id)
    }

    /// 按 ID 找盒子（可变）。
    pub fn box_mut(&mut self, id: &str) -> Option<&mut BoxState> {
        self.boxes.iter_mut().find(|state| state.id == id)
    }

    /// 重命名分类。属于明确的分类操作，任何显示状态下都写回 Base。
    pub fn rename(&mut self, id: &str, name: &str) -> Result<()> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            bail!("盒名不能为空");
        }
        let state = self.box_mut(id).context("盒子不存在")?;
        state.name = trimmed.to_string();
        Ok(())
    }

    /// 新建一个收纳盒，返回它的稳定 ID。
    ///
    /// 空白名被拒绝；允许重名，靠 ID 区分。
    pub fn create_box(&mut self, name: &str) -> Result<String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            bail!("盒名不能为空");
        }
        let state = BoxState::new(trimmed);
        let id = state.id.clone();
        self.boxes.push(state);
        Ok(id)
    }

    /// 删除空盒，或将整盒条目按原顺序追加到另一盒。所有校验都在修改前完成。
    pub fn remove_box(&mut self, id: &str, target: Option<&str>) -> Result<()> {
        self.validate()?;
        let Some(index) = self.boxes.iter().position(|b| b.id == id) else {
            bail!("收纳盒不存在")
        };
        if let Some(dest) = target {
            if dest == id || self.box_by_id(dest).is_none() {
                bail!("请选择另一个有效收纳盒");
            }
            if self.boxes[index].kind != self.box_by_id(dest).unwrap().kind {
                bail!("请转入同类型的收纳盒");
            }
            let target = self.box_by_id(dest).unwrap();
            if let Some(limit) = target.fixed_capacity(self.appearance.icon_dip) {
                let end = target
                    .items
                    .iter()
                    .fold(0, |next, it| it.slot.unwrap_or(next) + 1);
                if !self.boxes[index].items.is_empty()
                    && end + self.boxes[index].items.len() > limit
                {
                    bail!("目标盒的固定网格没有足够的连续空格");
                }
            }
            let mut source = self.boxes.remove(index);
            for item in &mut source.items {
                item.slot = None;
            }
            self.box_mut(dest).unwrap().items.append(&mut source.items);
        } else {
            if !self.boxes[index].items.is_empty() {
                bail!("仍有条目未还原，已保留原盒");
            }
            self.boxes.remove(index);
        }
        self.magnets.detach(&Member::Box(id.to_owned()));
        Ok(())
    }

    /// 插入位置以移除前的列表为准，先在副本中同时更新两盒，保存失败保留原顺序。
    pub fn reorder(
        &mut self,
        item: &str,
        target: &str,
        slot: usize,
        save: impl FnOnce(&Base) -> Result<()>,
    ) -> Result<()> {
        self.validate()?;
        let Some((source, index)) = self
            .boxes
            .iter()
            .enumerate()
            .find_map(|(i, b)| b.items.iter().position(|it| it.id == item).map(|j| (i, j)))
        else {
            bail!("原条目不存在");
        };
        let Some(dest) = self.boxes.iter().position(|b| b.id == target) else {
            bail!("目标盒不存在");
        };
        if slot > self.boxes[dest].items.len() {
            bail!("插入位置已失效");
        }
        let at = slot - usize::from(source == dest && index < slot);
        if source == dest && at == index {
            return Ok(());
        }
        let mut next = self.clone();
        let moved = next.boxes[source].items.remove(index);
        next.boxes[dest].items.insert(at, moved);
        // 显式连续排序时清除目标盒原有空格。
        for it in &mut next.boxes[dest].items {
            it.slot = None;
        }
        save(&next)?;
        *self = next;
        Ok(())
    }

    /// 同盒空位直接移动，落在图标上互换。跨盒占用时仅向后挪动连续冲突项。
    pub fn place_item(
        &mut self,
        id: &str,
        target: &str,
        slot: usize,
        save: impl FnOnce(&Base) -> Result<()>,
    ) -> Result<()> {
        self.validate()?;
        let mut next = self.clone();
        let src = next
            .boxes
            .iter()
            .position(|b| b.items.iter().any(|i| i.id == id))
            .context("条目不存在")?;
        let dst = next
            .boxes
            .iter()
            .position(|b| b.id == target)
            .context("目标盒不存在")?;
        if next.boxes[src].kind != next.boxes[dst].kind {
            bail!("不同类型的盒子不能直接交换文件");
        }
        next.boxes[dst].drop_slot(next.appearance.icon_dip, Some(slot), src == dst)?;
        let from = &mut next.boxes[src].items;
        let mut pos = 0;
        for it in from.iter_mut() {
            pos = *it.slot.get_or_insert(pos) + 1;
        }
        let moved = from.remove(from.iter().position(|i| i.id == id).context("条目不存在")?);
        if src == dst
            && let Some(other) = from.iter_mut().find(|i| i.slot == Some(slot))
        {
            other.slot = moved.slot;
            from.sort_by_key(|it| it.slot);
        }
        next.boxes[dst].insert_at(moved, Some(slot))?;
        next.boxes[src].compact_slots();
        next.validate()?;
        save(&next)?;
        *self = next;
        Ok(())
    }

    /// 追加一个条目，返回新条目的 ID。属于明确的文件操作，任何显示状态下都写回 Base。
    pub fn add_item(&mut self, id: &str, name: &str) -> Result<String> {
        if name.trim().is_empty() {
            bail!("条目名不能为空");
        }
        let state = self.box_mut(id).context("盒子不存在")?;
        let item = Item::new(name);
        let item_id = item.id.clone();
        state.items.push(item);
        Ok(item_id)
    }

    /// 移除一个条目。
    pub fn remove_item(&mut self, id: &str, item_id: &str) -> Result<()> {
        let state = self.box_mut(id).context("盒子不存在")?;
        let before = state.items.len();
        state.items.retain(|item| item.id != item_id);
        if state.items.len() == before {
            bail!("条目不存在：{item_id}");
        }
        Ok(())
    }

    /// 校验 ID 稳定且唯一，供保存前调用。
    ///
    /// ID 会被用作磁盘上的目录名，因此不允许是路径成分或包含分隔符。
    pub fn validate(&self) -> Result<()> {
        // 存储用户设定的 DIP 半径，窗口的临时裁剪值只用于绘制。
        if self.appearance.border_opacity > 100
            || self.appearance.tile_opacity > 100
            || self.appearance.opacity > 100
            || !(0.0..=40.0).contains(&self.appearance.radius_dip)
        {
            bail!("背景不透明度应为 0–100%，圆角应为 0–40 DIP");
        }
        if !(16..=56).contains(&self.appearance.icon_dip) {
            bail!("图标大小应为 16–56 DIP");
        }
        let mut boxes = BTreeSet::new();
        // 条目 ID 对应唯一实体，跨盒也不得重复引用。
        let mut items = BTreeSet::new();
        for state in &self.boxes {
            if state.icon_dip.is_some_and(|n| !(16..=56).contains(&n)) {
                bail!("盒子图标大小无效");
            }
            check_id(&state.id, "盒子")?;
            if !boxes.insert(state.id.clone()) {
                bail!("盒子 ID 重复：{}", state.id);
            }
            let mut next = Some(0);
            for item in &state.items {
                if let Some(n) = item.slot {
                    if n > 1_000_000 || next.is_none_or(|min| n < min) {
                        bail!("图标格号无效");
                    }
                    next = Some(n + 1);
                } else {
                    next = None;
                }
                check_id(&item.id, "条目")?;
                if item.target.is_some()
                    && (item.name.contains(['/', '\\', ':'])
                        || matches!(item.name.as_str(), "" | "." | "..")
                        || uuid::Uuid::parse_str(&item.id).is_err())
                {
                    bail!("条目路径无效");
                }
                if !items.insert(item.id.clone()) {
                    bail!("条目 ID 重复：{}", item.id);
                }
            }
        }
        // 拒绝悬空盒 ID 与跨组重复，防止拖动时出现多个候选组合。
        let mut members = BTreeSet::new();
        for group in &self.magnets.groups {
            if group.len() < 2 {
                bail!("组合至少需要两个成员");
            }
            for member in group {
                if !members.insert(member) {
                    bail!("组合成员重复");
                }
                if let Member::Box(id) = member
                    && !boxes.contains(id)
                {
                    bail!("组合引用的盒子不存在：{id}");
                }
            }
        }
        Ok(())
    }
}

/// 稳定 ID 校验：不能为空、不能是路径成分、不能包含分隔符。
fn check_id(value: &str, kind: &str) -> Result<()> {
    if value.trim().is_empty() {
        bail!("{kind} ID 不能为空");
    }
    if value == "." || value == ".." {
        bail!("{kind} ID 不能是路径成分：{value}");
    }
    if value.contains(['/', '\\', ':']) {
        bail!("{kind} ID 不能包含路径分隔符：{value}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 三种起点：0 常驻开、1 常驻关、2 手势隐藏。
    fn start(kind: usize) -> (Base, Session) {
        let mut base = Base::default();
        base.boxes.push(BoxState::new("第二个"));
        // 第二个盒初始折叠，用来验证逐盒还原。
        base.boxes[1].layout.collapsed = true;
        let mut session = Session::new();
        match kind {
            0 => {}
            1 => base.resident = false,
            _ => {
                assert!(session.toggle_gesture());
            }
        }
        (base, session)
    }

    #[test]
    fn p22_click_session_gate() {
        let (mut base, mut session) = start(0);
        assert!(!session.desktop_click(&base));
        base.desktop_gesture = true;
        assert!(session.desktop_click(&base));
        assert!(session.gesture_hidden());
        session.summon(&base);
        assert!(!session.desktop_click(&base));
        session.dismiss();
        base.resident = false;
        assert!(!session.desktop_click(&base));
        base.resident = true;
        assert!(session.desktop_click(&base));
        assert!(!session.gesture_hidden());
        assert!(session.desktop_click(&base));
        session.summon(&base);
        session.clear_gesture();
        assert!(session.summoning());
        assert!(!session.gesture_hidden());
    }

    #[test]
    fn p18_sort_positions_and_rollback() -> Result<()> {
        let mut b = Base::default();
        let first = b.boxes[0].id.clone();
        let second = b.create_box("第二盒")?;
        let a = b.add_item(&first, "a.url")?;
        let c = b.add_item(&first, "c.url")?;
        let d = b.add_item(&first, "d.url")?;
        let names = |base: &Base| {
            base.boxes[0]
                .items
                .iter()
                .map(|it| it.name.clone())
                .collect::<Vec<_>>()
        };
        b.reorder(&d, &first, 0, |_| Ok(()))?;
        assert_eq!(names(&b), ["d.url", "a.url", "c.url"]);
        b.reorder(&d, &first, 2, |_| Ok(()))?;
        assert_eq!(names(&b), ["a.url", "d.url", "c.url"]);
        b.reorder(&a, &first, 3, |_| Ok(()))?;
        assert_eq!(names(&b), ["d.url", "c.url", "a.url"]);
        let before = b.clone();
        assert!(
            b.reorder(&c, &second, 0, |_| bail!("模拟写入失败"))
                .is_err()
        );
        assert!(b.reorder("失效", &second, 0, |_| Ok(())).is_err());
        assert!(b.reorder(&c, &second, 1, |_| Ok(())).is_err());
        assert_eq!(before, b);
        b.reorder(&c, &second, 0, |next| next.validate())?;
        assert_eq!(names(&b), ["d.url", "a.url"]);
        assert_eq!(b.boxes[1].items[0].id, c);
        b.boxes[0].items.push(before.boxes[0].items[1].clone());
        assert!(b.validate().is_err());
        Ok(())
    }

    #[test]
    fn p17_open_failure_and_stale_result() {
        let (base, mut session) = start(1);
        let old = session.summon(&base);
        assert!(session.launch(old, Launch::Failed));
        assert_eq!(session.summon_token(), Some(old));
        session.dismiss();
        let now = session.summon(&base);
        assert!(!session.launch(old, Launch::Succeeded));
        assert_eq!(session.summon_token(), Some(now));
        assert!(session.launch(now, Launch::Succeeded));
        assert_eq!(session.shown(&base, &base.boxes[0].id), Some(Shown::Hidden));
    }

    /// 还原后的显示状态：只有常驻开且未手势隐藏才回到桌面层。
    fn assert_restored(base: &Base, session: &Session, visible: bool) {
        for state in &base.boxes {
            let shown = session.shown(base, &state.id).expect("盒子存在");
            if visible {
                assert_eq!(shown, Shown::Resident);
            } else {
                assert_eq!(shown, Shown::Hidden);
            }
        }
    }

    #[test]
    fn p05_modes() {
        for kind in 0..3 {
            let (mut base, mut session) = start(kind);
            let first = base.boxes[0].id.clone();
            let second = base.boxes[1].id.clone();
            let origin = base.boxes[0].layout.clone();
            let visible = kind == 0;

            // 起点：常驻开可见，常驻关与手势隐藏都不可见。
            assert_restored(&base, &session, visible);
            assert_eq!(session.gesture_hidden(), kind == 2);

            // 唤出：两盒都在原屏幕、原位置临时前置。
            let token = session.summon(&base);
            assert!(session.summoning());
            for state in &base.boxes {
                match session.shown(&base, &state.id) {
                    Some(Shown::Temporary(layout)) => assert_eq!(layout, state.layout),
                    other => panic!("唤出后应临时前置：{other:?}"),
                }
            }

            // 唤出后切换折叠并移动：只改临时布局，Base 不变。
            assert!(session.toggle_collapsed(&mut base, &first).unwrap());
            session.move_box(&mut base, &first, 500, 400).unwrap();
            assert!(!base.boxes[0].layout.collapsed);
            assert_eq!(base.boxes[0].layout, origin);
            match session.shown(&base, &first) {
                Some(Shown::Temporary(layout)) => {
                    assert!(layout.collapsed);
                    assert_eq!((layout.x, layout.y), (500, 400));
                }
                other => panic!("临时布局应生效：{other:?}"),
            }

            // 启动失败：保持前置，临时布局原样保留。
            assert!(session.launch(token, Launch::Failed));
            assert!(session.summoning());
            match session.shown(&base, &first) {
                Some(Shown::Temporary(layout)) => {
                    assert!(layout.collapsed);
                    assert_eq!((layout.x, layout.y), (500, 400));
                }
                other => panic!("失败后应保持前置：{other:?}"),
            }

            // 启动成功：逐盒还原，临时位置与折叠变化全部丢弃。
            assert!(session.launch(token, Launch::Succeeded));
            assert!(!session.summoning());
            assert_restored(&base, &session, visible);
            assert_eq!(base.boxes[0].layout, origin);
            assert!(base.boxes[1].layout.collapsed);

            // 再次唤出后取消：同样还原。
            let token = session.summon(&base);
            assert!(!session.toggle_collapsed(&mut base, &second).unwrap());
            assert!(session.launch(token, Launch::Cancelled));
            assert!(!session.summoning());
            assert_restored(&base, &session, visible);
            assert!(base.boxes[1].layout.collapsed);
        }

        // 普通模式：移动与折叠直接写回 Base。
        let (mut base, mut session) = start(0);
        let first = base.boxes[0].id.clone();
        session.move_box(&mut base, &first, -125, 260).unwrap();
        assert!(session.toggle_collapsed(&mut base, &first).unwrap());
        assert_eq!(base.boxes[0].layout.x, -125);
        assert_eq!(base.boxes[0].layout.y, 260);
        assert!(base.boxes[0].layout.collapsed);
        assert_eq!(session.shown(&base, &first), Some(Shown::Resident));

        // 锁定只限制手动移动，折叠仍然可用（已折叠 → 展开）。
        base.boxes[0].layout.locked = true;
        assert!(session.move_box(&mut base, &first, 0, 0).is_err());
        assert!(!session.toggle_collapsed(&mut base, &first).unwrap());
        assert!(!base.boxes[0].layout.collapsed);
        assert_eq!(base.boxes[0].layout.x, -125);

        // 临时唤出期间屏蔽桌面双击，避免错误恢复。
        let token = session.summon(&base);
        assert!(!session.toggle_gesture());
        assert!(!session.gesture_hidden());
        assert!(session.launch(token, Launch::Cancelled));

        // 迟到的启动结果不改变当前界面。
        let token = session.summon(&base);
        assert!(session.dismiss());
        let next = session.summon(&base);
        assert!(!session.launch(token, Launch::Succeeded));
        assert!(session.summoning());
        assert!(session.launch(next, Launch::Succeeded));
        assert!(!session.summoning());
        assert!(!session.dismiss());

        // 临时显示期间的明确分类与文件操作仍然保存。
        let token = session.summon(&base);
        base.rename(&first, "开发 工具").unwrap();
        let item = base.add_item(&first, "记事本.lnk").unwrap();
        assert!(session.launch(token, Launch::Succeeded));
        assert_eq!(base.boxes[0].name, "开发 工具");
        assert_eq!(base.boxes[0].items.len(), 1);
        base.remove_item(&first, &item).unwrap();
        assert!(base.boxes[0].items.is_empty());

        // 稳定 ID 与校验。
        assert_ne!(base.boxes[0].id, base.boxes[1].id);
        assert!(base.validate().is_ok());
        let mut broken = base.clone();
        broken.boxes.push(broken.boxes[0].clone());
        assert!(broken.validate().is_err());
        broken.boxes[2].id = "..".to_string();
        assert!(broken.validate().is_err());
        assert!(base.rename(&first, "  ").is_err());
        assert!(base.box_by_id("不存在").is_none());
    }
}

// 旧版本十槽不改变磁盘位置，两项新增插件位置分别往返。
#[test]
fn p2_positions() {
    let mut layout: Magnets = serde_json::from_str(
        r#"{"groups":[],"positions":[null,null,null,null,null,null,null,null,null,["screen",1,2]]}"#,
    ).unwrap();
    assert_eq!(layout.positions[9], Some(("screen".into(), 1, 2)));
    assert_eq!(layout.positions[10..], [None, None]);
    for i in [10, 11] {
        layout.positions[i] = Some(("screen".into(), i as i32, 4));
        let saved = serde_json::to_string(&layout).unwrap();
        assert_eq!(serde_json::from_str::<Magnets>(&saved).unwrap(), layout);
    }
}
