//! 控制窗的全局唤出键和临时取消键。

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey,
    UnregisterHotKey, VK_ESCAPE, VK_F1, VK_SPACE,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Toggle,
    Cancel,
    Scene(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Combo {
    modifiers: HOT_KEY_MODIFIERS,
    key: u32,
}

/// 允许任意顺序的修饰键。避免占用单个普通按键、系统 Win 组合和调试器保留的 F12。
fn parse(text: &str) -> Result<Combo> {
    let upper = text.to_ascii_uppercase();
    let mut parts = upper.split('+').map(str::trim);
    let key = parts.next_back().unwrap_or_default();
    let mut modifiers = MOD_NOREPEAT;
    for part in parts {
        let flag = match part {
            "CTRL" => MOD_CONTROL,
            "ALT" => MOD_ALT,
            "SHIFT" => MOD_SHIFT,
            _ => bail!("修饰键支持 Ctrl、Alt、Shift"),
        };
        if modifiers.contains(flag) {
            bail!("快捷键修饰键重复");
        }
        modifiers |= flag;
    }
    if modifiers == MOD_NOREPEAT {
        bail!("请至少使用一个修饰键，例如 Ctrl+Alt+Space");
    }
    let key = match key {
        "SPACE" => VK_SPACE.0 as u32,
        s if s.len() == 1 && s.as_bytes()[0].is_ascii_alphanumeric() => s.as_bytes()[0] as u32,
        s if s.starts_with('F') => {
            let n = s[1..].parse::<u32>().unwrap_or(0);
            if !(1..=24).contains(&n) || n == 12 {
                bail!("请使用 F1–F11 或 F13–F24");
            }
            VK_F1.0 as u32 + n - 1
        }
        _ => bail!("主键支持字母、数字、Space 和功能键"),
    };
    Ok(Combo { modifiers, key })
}

/// 注册成功后拥有唯一的注销责任。替换失败时只释放候选键。
struct Binding {
    id: i32,
    combo: Combo,
    release: Box<dyn Fn()>,
}

impl Drop for Binding {
    fn drop(&mut self) {
        (self.release)();
    }
}

fn register(hwnd: HWND, id: i32, combo: Combo) -> Result<Binding> {
    // 安全：控制窗属于当前 STA，注册编号由宿主分配，所有组合均禁用长按重复。
    unsafe { RegisterHotKey(Some(hwnd), id, combo.modifiers, combo.key) }?;
    Ok(Binding {
        id,
        combo,
        release: Box::new(move || {
            // 安全：宿主在销毁控制窗前于同一线程释放注册。
            if let Err(err) = unsafe { UnregisterHotKey(Some(hwnd), id) } {
                eprintln!("注销快捷键失败：{err}");
            }
        }),
    })
}

/// 主快捷键常驻，Esc 只在临时唤出时注册。
pub(crate) struct Hotkeys {
    hwnd: HWND,
    next_id: i32,
    scenes: [Option<Binding>; 3],
    toggle: Option<Binding>,
    cancel: Option<Binding>,
    register: fn(HWND, i32, Combo) -> Result<Binding>,
}

impl Hotkeys {
    pub fn new(hwnd: HWND) -> Self {
        #[cfg(test)]
        let register = simulated;
        Self {
            hwnd,
            next_id: 1,
            scenes: Default::default(),
            toggle: None,
            cancel: None,
            register,
        }
    }

    /// 每轮使用新编号，排队中的旧热键消息不会影响新会话。
    fn bind(&mut self, combo: Combo) -> Result<Binding> {
        let id = self.next_id;
        self.next_id = if id == 0xbfff { 1 } else { id + 1 };
        (self.register)(self.hwnd, id, combo)
    }

    /// 先注册候选组合，再提交配置，最后才释放旧组合。
    pub fn replace(&mut self, text: &str, save: impl FnOnce() -> Result<()>) -> Result<()> {
        let combo = parse(text)?;
        if self.toggle.as_ref().is_some_and(|key| key.combo == combo) {
            return save();
        }
        let candidate = self
            .bind(combo)
            .with_context(|| format!("{text} 已被占用或不可用，请更换快捷键"))?;
        save()?;
        self.toggle = Some(candidate);
        Ok(())
    }

    /// 单档冲突不影响其他场景和先注册的主唤出键。
    pub fn bind_scene(&mut self, slot: usize) -> Result<()> {
        let text = format!("Ctrl+Alt+{}", slot + 1);
        self.scenes[slot] = Some(
            self.bind(parse(&text)?)
                .with_context(|| format!("{text} 不可用，请从布局预设切换"))?,
        );
        Ok(())
    }

    /// Esc 冲突不影响主热键及托盘收回入口。
    pub fn escape(&mut self, active: bool) -> Result<()> {
        if !active {
            self.cancel = None;
        } else if self.cancel.is_none() {
            self.cancel = Some(self.bind(Combo {
                modifiers: MOD_NOREPEAT,
                key: VK_ESCAPE.0 as u32,
            })?);
        }
        Ok(())
    }

    /// 只接受仍在注册的消息编号。
    pub fn action(&self, id: i32) -> Option<Action> {
        if self.toggle.as_ref().is_some_and(|key| key.id == id) {
            Some(Action::Toggle)
        } else if self.cancel.as_ref().is_some_and(|key| key.id == id) {
            Some(Action::Cancel)
        } else {
            self.scenes
                .iter()
                .position(|v| v.as_ref().is_some_and(|k| k.id == id))
                .map(Action::Scene)
        }
    }

    /// 显式销毁控制窗时提前注销，避免之后对失效的窗口句柄操作。
    pub fn clear(&mut self) {
        self.cancel = None;
        self.scenes = Default::default();
        self.toggle = None;
    }

    pub fn id(&self, action: Action) -> Option<i32> {
        match action {
            Action::Scene(i) => self.scenes.get(i)?.as_ref(),
            Action::Toggle => self.toggle.as_ref(),
            Action::Cancel => self.cancel.as_ref(),
        }
        .map(|key| key.id)
    }
}

#[cfg(test)]
thread_local! {
    static REGISTERED: std::cell::RefCell<Vec<Combo>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// 模拟系统对重复组合的拒绝及注销行为，避免并行测试相互抢占热键。
#[cfg(test)]
fn simulated(_: HWND, id: i32, combo: Combo) -> Result<Binding> {
    REGISTERED.with(|cell| {
        if cell.borrow().contains(&combo) {
            bail!("组合已注册");
        }
        cell.borrow_mut().push(combo);
        Ok(Binding {
            id,
            combo,
            release: Box::new(move || {
                REGISTERED.with(|cell| cell.borrow_mut().retain(|item| *item != combo));
            }),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "需要交互桌面注册全局快捷键，单独运行以免影响隔离测试"]
    fn p11_hotkey_native_registration() -> Result<()> {
        // 只短暂占用罕用测试组合，不模拟系统键盘输入。释放后应能原样再次注册。
        let root = tempfile::tempdir()?;
        let host = crate::win::host::Host::start(root.path())?;
        let hwnd = host.control().unwrap();
        let combo = parse("Ctrl+Alt+Shift+F23")?;
        let first = register(hwnd, 70, combo)?;
        drop(first);
        drop(register(hwnd, 71, combo)?);
        Ok(())
    }

    #[test]
    fn p11_hotkey_conflict_repeat_and_exit() -> Result<()> {
        // 每个测试线程有自己的模拟注册表，不拦截真实用户的键盘输入。
        let mut keys = Hotkeys::new(HWND::default());
        keys.replace("Ctrl+Alt+Space", || Ok(()))?;
        let original = keys.toggle.as_ref().unwrap().id;
        assert_eq!(keys.action(original), Some(Action::Toggle));
        let combo = parse("alt + CTRL + space")?;
        assert_eq!(combo.modifiers, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT);
        // 模拟按住按键：系统只应派发首次按下，松开再按允许第二次触发。
        let presses = [false, true, true, false];
        assert_eq!(
            presses
                .iter()
                .filter(|repeat| !**repeat || !combo.modifiers.contains(MOD_NOREPEAT))
                .count(),
            2
        );
        let mut other = Hotkeys::new(HWND::default());
        other.replace("Ctrl+Shift+K", || Ok(()))?;
        assert!(
            keys.replace("Shift+Ctrl+K", || panic!("冲突时不写盘"))
                .is_err()
        );
        assert_eq!(keys.action(original), Some(Action::Toggle));
        assert!(
            keys.replace("Ctrl+Alt+J", || anyhow::bail!("保存失败"))
                .is_err()
        );
        assert_eq!(keys.action(original), Some(Action::Toggle));
        keys.replace("Ctrl+Alt+J", || Ok(()))?;
        assert_eq!(keys.action(original), None);
        keys.escape(true)?;
        assert!(other.escape(true).is_err());
        keys.escape(false)?;
        other.escape(true)?;
        drop(other);
        keys.escape(true)?;
        drop(keys);
        assert!(REGISTERED.with(|cell| cell.borrow().is_empty()));
        Ok(())
    }

    #[test]
    fn desktop_scene_conflict() -> Result<()> {
        let mut keys = Hotkeys::new(HWND::default());
        keys.replace("Ctrl+Alt+2", || Ok(()))?;
        keys.bind_scene(0)?;
        assert!(keys.bind_scene(1).is_err());
        keys.bind_scene(2)?;
        for action in [Action::Toggle, Action::Scene(0), Action::Scene(2)] {
            assert_eq!(keys.action(keys.id(action).unwrap()), Some(action));
        }
        keys.clear();
        assert!(REGISTERED.with(|cell| cell.borrow().is_empty()));
        Ok(())
    }

    #[test]
    fn p11_hotkey_validation() {
        // 第 10 项保存的配置不含快捷键，升级后应自动采用默认值。
        let mut previous = serde_json::to_value(crate::model::Base::default()).unwrap();
        previous.as_object_mut().unwrap().remove("hotkey");
        let restored: crate::model::Base = serde_json::from_value(previous).unwrap();
        assert_eq!(restored.hotkey, "Ctrl+Alt+Space");
        for invalid in [
            "",
            "Esc",
            "Space",
            "Ctrl+Ctrl+A",
            "Ctrl+Alt",
            "Ctrl+F12",
            "Alt+A+B",
            "Ctrl+键",
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
        for valid in ["Ctrl+Alt+Space", "Ctrl+Shift+9", "Alt+F9"] {
            assert!(parse(valid).is_ok(), "{valid}");
        }
    }
}
