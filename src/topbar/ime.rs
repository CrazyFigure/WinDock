//! 顶部栏输入法状态采集、TSF 档案枚举与中英/输入法切换支持（跨进程安全）。

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{implement, Interface, GUID, PCWSTR, PWSTR, VARIANT};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, WPARAM};
use windows::Win32::Globalization::{GetLocaleInfoW, LOCALE_SLANGUAGE, LOCALE_SLOCALIZEDDISPLAYNAME};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER,
    HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_DWORD, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomation2, IUIAutomationElement, SetWinEventHook,
    TreeScope_Descendants, UIA_AutomationIdPropertyId, UIA_ButtonControlTypeId,
    UIA_ControlTypePropertyId, UnhookWinEvent, HWINEVENTHOOK,
};
use windows::Win32::UI::Input::Ime::{
    ImmGetContext, ImmGetConversionStatus, ImmGetDefaultIMEWnd, ImmGetOpenStatus,
    ImmReleaseContext, ImmSetConversionStatus, ImmSetOpenStatus, IME_CMODE_KATAKANA,
    IME_CMODE_NATIVE, IME_CMODE_SYMBOL, IME_CONVERSION_MODE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardLayout, GetKeyboardLayoutList, HKL};
use windows::Win32::UI::Shell::SHLoadIndirectString;
use windows::Win32::UI::TextServices::{
    CLSID_TF_InputProcessorProfiles, CLSID_TF_ThreadMgr, GUID_TFCAT_TIP_KEYBOARD,
    ITfInputProcessorProfileActivationSink, ITfInputProcessorProfileActivationSink_Impl,
    ITfInputProcessorProfileMgr, ITfInputProcessorProfiles, ITfSource, ITfThreadMgr,
    TF_INPUTPROCESSORPROFILE, TF_IPP_FLAG_ACTIVE, TF_IPP_FLAG_ENABLED,
    TF_IPP_FLAG_SUBSTITUTEDBYINPUTPROCESSOR, TF_IPPMF_DONTCARECURRENTINPUTLANGUAGE,
    TF_IPPMF_ENABLEPROFILE, TF_IPPMF_FORSESSION, TF_PROFILETYPE_INPUTPROCESSOR,
    TF_PROFILETYPE_KEYBOARDLAYOUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetGUIThreadInfo, GetWindowThreadProcessId, IsWindow, PostMessageW,
    SendMessageTimeoutW, EVENT_OBJECT_FOCUS, EVENT_OBJECT_IME_CHANGE, EVENT_OBJECT_IME_SHOW,
    GUITHREADINFO, SMTO_ABORTIFHUNG, WINEVENT_OUTOFCONTEXT, WM_APP, WM_INPUTLANGCHANGEREQUEST,
};

use crate::win32::{class_name, from_wide, wide};

/// 输入法状态变更异步通知消息（投递至主窗口）。
pub const WM_APP_IME_SYNC: u32 = WM_APP + 36;

const WM_IME_CONTROL_MSG: u32 = 0x0283;
const IMC_GETCONVERSIONMODE: usize = 0x0001;
const IMC_SETCONVERSIONMODE: usize = 0x0002;
const IMC_GETOPENSTATUS: usize = 0x0005;
const IMC_SETOPENSTATUS: usize = 0x0006;

/// 键盘输入法类别 GUID 字符串（{34745C63-B2F0-4784-8B67-5E12C8701A31}）。
const KEYBOARD_CAT_STR: &str = "{34745C63-B2F0-4784-8B67-5E12C8701A31}";

/// 单个可选输入法或键盘布局条目。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImeLayoutItem {
    pub is_tip: bool,
    pub langid: u16,
    pub clsid: GUID,
    pub guid_profile: GUID,
    pub hkl: isize,
    pub name: String,
    pub is_chinese: bool,
    pub active: bool,
}

/// 顶部栏输入法面板快照。
#[derive(Clone, Debug, Default)]
pub struct ImeStateSnapshot {
    pub items: Vec<ImeLayoutItem>,
    pub native: bool,
    pub cur_chinese: bool,
    pub active_name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveTipCache {
    langid: u16,
    clsid: GUID,
    guid_profile: GUID,
    hkl: isize,
    is_tip: bool,
}

impl ActiveTipCache {
    /// 同语言的多个输入法可能共用 HKL，必须同时核对文本服务和档案 GUID。
    fn matches(self, item: &ImeLayoutItem) -> bool {
        self.langid == item.langid
            && self.is_tip == item.is_tip
            && if self.is_tip {
                self.clsid == item.clsid && self.guid_profile == item.guid_profile
            } else {
                self.hkl == item.hkl
            }
    }
}

/// 任务栏输入法模式指示器解析结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum UiaImeMode {
    Chinese,
    English,
    Disabled,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct UiaRawState {
    valid: bool,
    switcher_name: String,
    ime_btn_name: String,
}

#[derive(Clone, Debug, Default)]
struct UiaImeSnapshot {
    raw: UiaRawState,
    mode: UiaImeMode,
    updated_at: Option<Instant>,
    session_profile: Option<ActiveTipCache>,
}

#[derive(Clone, Debug)]
struct ManualProfileSwitch {
    cache: ActiveTipCache,
    at: Instant,
    uia_at_switch: String,
    session_at_switch: Option<ActiveTipCache>,
}

#[derive(Clone, Copy, Debug)]
struct ImmTrackState {
    fg_hwnd: isize,
    tid: u32,
    eval: Option<bool>,
    changed_at: Option<Instant>,
}

/// 多来源中英文模式仲裁输入参数。
#[derive(Clone, Copy, Debug)]
pub struct NativeProbeInput {
    pub non_text_target: bool,
    pub imm_conv: Option<usize>,
    pub imm_eval: Option<bool>,
    pub imm_recently_changed: bool,
    pub uia_mode: UiaImeMode,
    pub uia_newer_than_manual: bool,
    pub manual_native: Option<bool>,
    pub last_known_native: Option<bool>,
}

struct UiaWorkerInner {
    stop: bool,
    requested_seq: u64,
    completed_seq: u64,
    last_request_at: Option<Instant>,
    snapshot: UiaImeSnapshot,
}

struct UiaWorkerHandle {
    shared: Arc<(Mutex<UiaWorkerInner>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

static MAIN_HWND: Mutex<isize> = Mutex::new(0);
static IME_HOOKS: Mutex<Vec<isize>> = Mutex::new(Vec::new());
static LAST_EVENT_AT: Mutex<Option<Instant>> = Mutex::new(None);
static LAST_TSF_ACTIVE: Mutex<Option<ActiveTipCache>> = Mutex::new(None);
static LAST_SEEN_ASSEMBLY: Mutex<Option<ActiveTipCache>> = Mutex::new(None);
static LAST_UIA_SWITCHER: Mutex<Option<String>> = Mutex::new(None);
static LAST_MANUAL_PROFILE: Mutex<Option<ManualProfileSwitch>> = Mutex::new(None);
static LAST_KNOWN_NATIVE: Mutex<Option<bool>> = Mutex::new(None);
static LAST_MANUAL_NATIVE: Mutex<Option<(bool, Instant, Option<Instant>)>> = Mutex::new(None);
static LAST_IMM_STATE: Mutex<Option<ImmTrackState>> = Mutex::new(None);
static UIA_DIRTY: AtomicBool = AtomicBool::new(false);
static UIA_WORKER: Mutex<Option<UiaWorkerHandle>> = Mutex::new(None);
static TSF_EPOCH: AtomicU64 = AtomicU64::new(0);

struct ThreadTsfState {
    thread_mgr: Option<ITfThreadMgr>,
    profiles_source: Option<ITfSource>,
    sink_cookie: u32,
}

impl Default for ThreadTsfState {
    fn default() -> Self {
        Self {
            thread_mgr: None,
            profiles_source: None,
            sink_cookie: 0,
        }
    }
}

thread_local! {
    static THREAD_TSF: RefCell<ThreadTsfState> = RefCell::new(ThreadTsfState::default());
}

#[implement(ITfInputProcessorProfileActivationSink)]
struct ProfileActivationSink;

impl ITfInputProcessorProfileActivationSink_Impl for ProfileActivationSink_Impl {
    fn OnActivated(
        &self,
        dwprofiletype: u32,
        langid: u16,
        clsid: *const GUID,
        catid: *const GUID,
        guidprofile: *const GUID,
        hkl: HKL,
        dwflags: u32,
    ) -> windows::core::Result<()> {
        // 仅记录键盘输入法类别的激活事件，并通知主窗口刷新顶部栏显示
        let is_kbd_cat = unsafe { catid.is_null() || *catid == GUID_TFCAT_TIP_KEYBOARD };
        if is_kbd_cat && (dwflags & TF_IPSINK_ACTIVE) != 0 {
            let c = unsafe { if clsid.is_null() { GUID::zeroed() } else { *clsid } };
            let p = unsafe { if guidprofile.is_null() { GUID::zeroed() } else { *guidprofile } };
            let is_tip = dwprofiletype == TF_PROFILETYPE_INPUTPROCESSOR && c != GUID::zeroed();
            if let Ok(mut guard) = LAST_TSF_ACTIVE.lock() {
                *guard = Some(ActiveTipCache {
                    langid,
                    clsid: c,
                    guid_profile: p,
                    hkl: hkl.0 as isize,
                    is_tip,
                });
            }
            TSF_EPOCH.fetch_add(1, Ordering::Relaxed);
            post_ime_sync();
        }
        Ok(())
    }
}

const TF_IPSINK_ACTIVE: u32 = 1;

fn post_ime_sync() {
    if let Ok(guard) = MAIN_HWND.lock() {
        let h = *guard;
        if h != 0 {
            unsafe {
                let _ = PostMessageW(HWND(h as *mut _), WM_APP_IME_SYNC, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// 在当前 UI 线程上按需激活 TSF ThreadMgr，确保 TSF 接口与会话切换正常工作。
fn ensure_tsf_thread(advise_sink: bool) {
    THREAD_TSF.with(|cell| {
        let mut st = cell.borrow_mut();
        unsafe {
            if st.thread_mgr.is_none() {
                if let Ok(tm) = CoCreateInstance::<_, ITfThreadMgr>(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER) {
                    if tm.Activate().is_ok() {
                        st.thread_mgr = Some(tm);
                    }
                }
            }
            if advise_sink && st.sink_cookie == 0 {
                if let Ok(profs) = CoCreateInstance::<_, ITfInputProcessorProfiles>(
                    &CLSID_TF_InputProcessorProfiles,
                    None,
                    CLSCTX_INPROC_SERVER,
                ) {
                    if let Ok(src) = profs.cast::<ITfSource>() {
                        let sink: ITfInputProcessorProfileActivationSink = ProfileActivationSink.into();
                        if let Ok(cookie) = src.AdviseSink(
                            &ITfInputProcessorProfileActivationSink::IID,
                            &sink,
                        ) {
                            st.profiles_source = Some(src);
                            st.sink_cookie = cookie;
                        }
                    }
                }
            }
        }
    });
}

struct CachedUiaHandles {
    tray_hwnd: isize,
    switcher: Option<IUIAutomationElement>,
    ime_btn: Option<IUIAutomationElement>,
    last_scan_at: Option<Instant>,
}

impl Default for CachedUiaHandles {
    fn default() -> Self {
        Self {
            tray_hwnd: 0,
            switcher: None,
            ime_btn: None,
            last_scan_at: None,
        }
    }
}

/// 将多行文本或状态栏无障碍名称解析为任务栏输入法中英模式。
pub fn parse_uia_ime_mode(name: &str) -> UiaImeMode {
    let clean = name.replace(['\u{200E}', '\u{200F}'], "");
    let lower = clean.to_lowercase();
    if lower.contains("已禁用输入法")
        || lower.contains("禁用输入法")
        || lower.contains("ime is disabled")
        || lower.contains("ime disabled")
    {
        return UiaImeMode::Disabled;
    }
    let has_line = |target: &[&str]| {
        clean
            .lines()
            .map(str::trim)
            .any(|line| target.contains(&line))
    };
    if lower.contains("中文模式") || lower.contains("chinese mode") || has_line(&["中", "中模式"]) {
        return UiaImeMode::Chinese;
    }
    if lower.contains("英文模式") || lower.contains("english mode") || has_line(&["英", "英模式"]) {
        return UiaImeMode::English;
    }
    let has_zh = lower.contains("中文");
    let has_en = lower.contains("英文");
    match (has_zh, has_en) {
        (true, false) => UiaImeMode::Chinese,
        (false, true) => UiaImeMode::English,
        _ => UiaImeMode::Unknown,
    }
}

/// 根据任务栏 `InputSwitcher` 的无障碍文本判断是否为中文输入法语言。
fn parse_uia_switcher_chinese(switcher_text: &str) -> Option<bool> {
    let clean = switcher_text.replace(['\u{200E}', '\u{200F}'], "");
    let lower = clean.to_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("英语")
        || lower.contains("english")
        || lower.contains("美式键盘")
        || lower.contains("united states")
    {
        return Some(false);
    }
    if lower.contains("中文")
        || lower.contains("chinese")
        || lower.contains("微信输入法")
        || lower.contains("wetype")
        || lower.contains("微软拼音")
        || lower.contains("microsoft pinyin")
        || lower.contains("搜狗")
        || lower.contains("五笔")
    {
        return Some(true);
    }
    None
}

/// 根据任务栏 `InputSwitcher` 文本在已枚举输入法列表中匹配最可信的活跃项索引。
pub fn match_profile_by_uia_name(items: &[ImeLayoutItem], uia_text: &str) -> Option<usize> {
    let clean = uia_text.replace(['\u{200E}', '\u{200F}'], "");
    let full_lower = clean.to_lowercase();
    if full_lower.trim().is_empty() {
        return None;
    }
    let lines: Vec<String> = clean
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect();

    let mut best: Option<(usize, usize)> = None;
    for (idx, item) in items.iter().enumerate() {
        let name_trim = item.name.trim();
        if name_trim.is_empty() {
            continue;
        }
        let name_lower = name_trim.to_lowercase();
        let name_chars = name_lower.chars().count();
        let mut parts = name_lower.split(" - ");
        let core_lower = parts.next().unwrap_or(&name_lower).trim();
        let tail_lower = parts.next().unwrap_or("").trim();

        let score = if lines.iter().any(|l| l == &name_lower) {
            1000 + name_chars
        } else if lines.iter().any(|l| l.contains(&name_lower)) || full_lower.contains(&name_lower) {
            600 + name_chars
        } else if core_lower.chars().count() >= 2
            && (lines.iter().any(|l| l == core_lower) || full_lower.contains(core_lower))
        {
            350 + core_lower.chars().count()
        } else if tail_lower.chars().count() >= 2
            && (lines.iter().any(|l| l == tail_lower) || full_lower.contains(tail_lower))
        {
            300 + tail_lower.chars().count()
        } else if (name_lower.contains("微信") && full_lower.contains("wetype"))
            || (name_lower.contains("wetype") && full_lower.contains("微信"))
        {
            200
        } else if (name_lower.contains("微软拼音") || name_lower.contains("microsoft pinyin"))
            && (full_lower.contains("微软拼音") || full_lower.contains("microsoft pinyin"))
        {
            200
        } else if (name_lower.contains("美式键盘") || name_lower == "us")
            && (full_lower.contains("美式键盘") || full_lower.contains("united states"))
        {
            180
        } else {
            0
        };

        if score > 0 && best.is_none_or(|(_, prev)| score > prev) {
            best = Some((idx, score));
        }
    }
    best.map(|(idx, _)| idx)
}

fn read_element_text(uia: &IUIAutomation, el: &IUIAutomationElement) -> Option<String> {
    unsafe {
        let name = el.CurrentName().ok()?.to_string();
        let help = el.CurrentHelpText().ok().map(|b| b.to_string()).unwrap_or_default();
        let full_desc = el
            .cast::<windows::Win32::UI::Accessibility::IUIAutomationElement6>()
            .ok()
            .and_then(|e6| e6.CurrentFullDescription().ok())
            .map(|b| b.to_string())
            .unwrap_or_default();
        let name_trim = name.trim();
        let help_trim = help.trim();
        let full_trim = full_desc.trim();
        let mut combined = if help_trim.is_empty() || name_trim.contains(help_trim) {
            name_trim.to_string()
        } else if name_trim.is_empty() {
            help_trim.to_string()
        } else {
            format!("{name_trim}\n{help_trim}")
        };
        if !full_trim.is_empty() && !combined.contains(full_trim) {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(full_trim);
        }
        // 若主元素仅暴露极短文本且尚未包含多行详情，补充读取后代节点名称（兼容紧凑任务栏 XAML 模板）
        if combined.chars().count() <= 8 && !combined.contains('\n') {
            if let Ok(cond) = uia.CreateTrueCondition() {
                if let Ok(children) = el.FindAll(TreeScope_Descendants, &cond) {
                    if let Ok(len) = children.Length() {
                        for i in 0..len {
                            let Ok(ch) = children.GetElement(i) else { continue };
                            let Ok(cn) = ch.CurrentName() else { continue };
                            let ct = cn.to_string();
                            let ct = ct.trim();
                            if !ct.is_empty() && !combined.contains(ct) {
                                if !combined.is_empty() {
                                    combined.push('\n');
                                }
                                combined.push_str(ct);
                            }
                        }
                    }
                }
            }
        }
        Some(combined)
    }
}

fn rebind_tray_ime_elements(uia: &IUIAutomation, tray: HWND, cache: &mut CachedUiaHandles) {
    unsafe {
        let Ok(root) = uia.ElementFromHandle(tray) else {
            return;
        };
        // 即使 Shell_TrayWnd 被 WinDock SW_HIDE 隐藏，仍直接按 AutomationId 查找不跳过 Offscreen 元素
        if cache.switcher.is_none() {
            if let Ok(cond) =
                uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from("InputSwitcher"))
            {
                if let Ok(el) = root.FindFirst(TreeScope_Descendants, &cond) {
                    cache.switcher = Some(el);
                }
            }
        }
        if cache.ime_btn.is_none() {
            if let Ok(cond) = uia.CreatePropertyCondition(
                UIA_AutomationIdPropertyId,
                &VARIANT::from("InputMethodEditorMenu"),
            ) {
                if let Ok(el) = root.FindFirst(TreeScope_Descendants, &cond) {
                    cache.ime_btn = Some(el);
                }
            }
        }
        if cache.switcher.is_none() || cache.ime_btn.is_none() {
            let Ok(btn_cond) =
                uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ButtonControlTypeId.0))
            else {
                return;
            };
            let Ok(buttons) = root.FindAll(TreeScope_Descendants, &btn_cond) else {
                return;
            };
            let Ok(len) = buttons.Length() else {
                return;
            };
            for i in 0..len {
                let Ok(el) = buttons.GetElement(i) else { continue };
                let auto_id = el.CurrentAutomationId().ok().map(|b| b.to_string()).unwrap_or_default();
                let name = el.CurrentName().ok().map(|b| b.to_string()).unwrap_or_default();
                if cache.switcher.is_none()
                    && (auto_id.contains("InputSwitch")
                        || name.contains("输入指示")
                        || name.contains("Input indicator"))
                {
                    cache.switcher = Some(el);
                    continue;
                }
                if cache.ime_btn.is_none()
                    && (auto_id.contains("InputMethodEditor")
                        || name.contains("输入法模式")
                        || name.contains("中文模式")
                        || name.contains("英文模式")
                        || name.contains("已禁用输入法"))
                {
                    cache.ime_btn = Some(el);
                }
            }
        }
    }
}

fn read_uia_state(uia: &IUIAutomation, cache: &mut CachedUiaHandles) -> UiaImeSnapshot {
    let Some(tray) = crate::taskbar::primary_taskbar() else {
        *cache = CachedUiaHandles::default();
        return UiaImeSnapshot::default();
    };
    if tray.0 as isize != cache.tray_hwnd {
        *cache = CachedUiaHandles {
            tray_hwnd: tray.0 as isize,
            ..Default::default()
        };
    }

    let mut switcher_name = cache
        .switcher
        .as_ref()
        .and_then(|el| read_element_text(uia, el));
    if switcher_name.as_deref().is_none_or(str::is_empty) {
        cache.switcher = None;
        switcher_name = None;
    }

    let mut ime_btn_name = cache
        .ime_btn
        .as_ref()
        .and_then(|el| read_element_text(uia, el));
    if ime_btn_name.as_deref().is_none_or(str::is_empty) {
        cache.ime_btn = None;
        ime_btn_name = None;
    }

    if (switcher_name.is_none() || ime_btn_name.is_none())
        && cache
            .last_scan_at
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(1800))
    {
        cache.last_scan_at = Some(Instant::now());
        rebind_tray_ime_elements(uia, tray, cache);
        if switcher_name.is_none() {
            switcher_name = cache
                .switcher
                .as_ref()
                .and_then(|el| read_element_text(uia, el));
        }
        if ime_btn_name.is_none() {
            ime_btn_name = cache
                .ime_btn
                .as_ref()
                .and_then(|el| read_element_text(uia, el));
        }
    }

    let switcher_str = switcher_name.unwrap_or_default();
    let ime_btn_str = ime_btn_name.unwrap_or_default();
    let valid = !switcher_str.is_empty() || !ime_btn_str.is_empty();
    let mode = if ime_btn_str.is_empty() {
        UiaImeMode::Unknown
    } else {
        parse_uia_ime_mode(&ime_btn_str)
    };
    UiaImeSnapshot {
        raw: UiaRawState {
            valid,
            switcher_name: switcher_str,
            ime_btn_name: ime_btn_str,
        },
        mode,
        updated_at: Some(Instant::now()),
        session_profile: None,
    }
}

/// 在未激活 TSF ThreadMgr 的后台线程读取系统会话档案。
/// 界面线程已激活本地 TSF，会读到本线程的档案，可能漏掉外部窗口的 Ctrl+Shift 切换。
fn read_session_profile() -> Option<ActiveTipCache> {
    unsafe {
        let mgr: ITfInputProcessorProfileMgr =
            CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER).ok()?;
        let mut profile = TF_INPUTPROCESSORPROFILE::default();
        mgr.GetActiveProfile(&GUID_TFCAT_TIP_KEYBOARD, &mut profile).ok()?;
        if profile.dwFlags & TF_IPP_FLAG_ACTIVE == 0 {
            return None;
        }
        let hkl = profile.hkl.0 as isize;
        // 无有效档案标识时保留为空，让调用方继续用任务栏等来源判断。
        let has_tip_id = profile.clsid != GUID::zeroed() && profile.guidProfile != GUID::zeroed();
        let is_tip = match profile.dwProfileType {
            TF_PROFILETYPE_INPUTPROCESSOR if has_tip_id => true,
            TF_PROFILETYPE_KEYBOARDLAYOUT if hkl != 0 => false,
            _ => return None,
        };
        Some(ActiveTipCache {
            langid: profile.langid,
            clsid: profile.clsid,
            guid_profile: profile.guidProfile,
            hkl: if is_tip { 0 } else { hkl },
            is_tip,
        })
    }
}

fn start_uia_worker() {
    let mut guard = UIA_WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some() {
        return;
    }
    let shared = Arc::new((
        Mutex::new(UiaWorkerInner {
            stop: false,
            requested_seq: 1,
            completed_seq: 0,
            last_request_at: Some(Instant::now()),
            snapshot: UiaImeSnapshot::default(),
        }),
        Condvar::new(),
    ));
    let worker_shared = Arc::clone(&shared);
    let handle = thread::Builder::new()
        .name("ime-uia".into())
        .spawn(move || unsafe {
            if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                return;
            }
            struct ComGuard;
            impl Drop for ComGuard {
                fn drop(&mut self) {
                    unsafe { CoUninitialize() };
                }
            }
            let _com = ComGuard;

            let uia: Option<IUIAutomation> =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
            if let Some(ref client_root) = uia {
                if let Ok(c2) = client_root.cast::<IUIAutomation2>() {
                    let _ = c2.SetConnectionTimeout(150);
                    let _ = c2.SetTransactionTimeout(150);
                }
            }
            let mut cached = CachedUiaHandles::default();
            let (lock, cvar) = &*worker_shared;

            loop {
                let target_seq = {
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !st.stop && st.requested_seq <= st.completed_seq {
                        st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                    if st.stop {
                        break;
                    }
                    st.requested_seq
                };

                let mut snap = match uia.as_ref() {
                    Some(client) => read_uia_state(client, &mut cached),
                    None => UiaImeSnapshot::default(),
                };
                snap.session_profile = read_session_profile();

                let changed = {
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    // 同语言档案切换时，任务栏文字和中英标记都可能保持原样。
                    let is_changed = snap.session_profile != st.snapshot.session_profile
                        || (snap.raw.valid && snap.raw != st.snapshot.raw);
                    st.snapshot = snap;
                    st.completed_seq = target_seq;
                    if is_changed {
                        UIA_DIRTY.store(true, Ordering::Release);
                    }
                    cvar.notify_all();
                    is_changed
                };

                if changed {
                    post_ime_sync();
                }
            }
        })
        .ok();
    *guard = Some(UiaWorkerHandle {
        shared,
        thread: handle,
    });
}

fn stop_uia_worker() {
    let mut handle = {
        let mut guard = UIA_WORKER.lock().unwrap_or_else(|e| e.into_inner());
        guard.take()
    };
    if let Some(ref mut worker) = handle {
        let (lock, cvar) = &*worker.shared;
        {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            cvar.notify_all();
        }
        if let Some(th) = worker.thread.take() {
            let _ = th.join();
        }
    }
}

/// 异步触发后台任务栏 UIA 输入法状态采样。
pub fn request_uia_refresh() {
    let shared = {
        let guard = UIA_WORKER.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|h| Arc::clone(&h.shared))
    };
    let Some(shared) = shared else { return };
    let (lock, cvar) = &*shared;
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    if !st.stop {
        st.requested_seq = st.requested_seq.saturating_add(1);
        st.last_request_at = Some(Instant::now());
        cvar.notify_all();
    }
}

/// 节流版异步 UIA 刷新请求（供定时器与高频事件调用，避免冗余 COM 访问）。
pub fn request_uia_refresh_throttled(min_interval_ms: u64) {
    let shared = {
        let guard = UIA_WORKER.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|h| Arc::clone(&h.shared))
    };
    let Some(shared) = shared else { return };
    let (lock, cvar) = &*shared;
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    if st.stop {
        return;
    }
    if let Some(t) = st.last_request_at {
        if t.elapsed() < Duration::from_millis(min_interval_ms) {
            return;
        }
    }
    st.requested_seq = st.requested_seq.saturating_add(1);
    st.last_request_at = Some(Instant::now());
    cvar.notify_all();
}

/// 检查并清除后台 UIA 采集到的变更标记。
pub fn poll_uia_dirty() -> bool {
    UIA_DIRTY.swap(false, Ordering::AcqRel)
}

fn get_uia_snapshot(max_wait_ms: u64, force_refresh: bool) -> UiaImeSnapshot {
    let shared = {
        let guard = UIA_WORKER.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|h| Arc::clone(&h.shared))
    };
    let Some(shared) = shared else {
        return UiaImeSnapshot::default();
    };
    let (lock, cvar) = &*shared;
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    if force_refresh && !st.stop {
        st.requested_seq = st.requested_seq.saturating_add(1);
        st.last_request_at = Some(Instant::now());
        cvar.notify_all();
    }
    let want_seq = if force_refresh {
        st.requested_seq
    } else if st.completed_seq == 0 && max_wait_ms > 0 {
        1
    } else {
        0
    };
    if want_seq > 0 && st.completed_seq < want_seq && max_wait_ms > 0 {
        let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
        while !st.stop && st.completed_seq < want_seq {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next_st, timeout_res) = cvar
                .wait_timeout(st, rem)
                .unwrap_or_else(|e| e.into_inner());
            st = next_st;
            if timeout_res.timed_out() {
                break;
            }
        }
    }
    st.snapshot.clone()
}

/// 安装输入法事件钩子、后台 UIA 采集线程与 TSF 激活监听，捕获外部 Shift 与 Ctrl+Shift 切换。
pub fn install(main_hwnd: HWND) {
    if let Ok(mut guard) = MAIN_HWND.lock() {
        *guard = main_hwnd.0 as isize;
    }
    ensure_tsf_thread(true);
    start_uia_worker();
    let mut hooks = IME_HOOKS.lock().unwrap_or_else(|e| e.into_inner());
    if !hooks.is_empty() {
        return;
    }
    unsafe {
        for (a, b) in [
            (EVENT_OBJECT_IME_SHOW, EVENT_OBJECT_IME_CHANGE),
            (EVENT_OBJECT_FOCUS, EVENT_OBJECT_FOCUS),
        ] {
            let h = SetWinEventHook(a, b, None, Some(on_ime_win_event), 0, 0, WINEVENT_OUTOFCONTEXT);
            if !h.is_invalid() {
                hooks.push(h.0 as isize);
            }
        }
    }
}

/// 卸载输入法钩子、后台 UIA 线程与当前线程的 TSF 会话资源。
pub fn uninstall() {
    if let Ok(mut guard) = MAIN_HWND.lock() {
        *guard = 0;
    }
    let mut hooks = IME_HOOKS.lock().unwrap_or_else(|e| e.into_inner());
    for h in hooks.drain(..) {
        unsafe {
            let _ = UnhookWinEvent(HWINEVENTHOOK(h as *mut _));
        }
    }
    stop_uia_worker();
    THREAD_TSF.with(|cell| {
        let mut st = cell.borrow_mut();
        unsafe {
            if st.sink_cookie != 0 {
                if let Some(src) = st.profiles_source.take() {
                    let _ = src.UnadviseSink(st.sink_cookie);
                }
                st.sink_cookie = 0;
            }
            if let Some(tm) = st.thread_mgr.take() {
                let _ = tm.Deactivate();
            }
        }
    });
}

unsafe extern "system" fn on_ime_win_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    // 节流高频焦点与输入法内部事件，避免无意义唤醒主循环
    let min_gap_ms = if event == EVENT_OBJECT_IME_CHANGE { 10 } else { 25 };
    {
        let mut last = LAST_EVENT_AT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = *last {
            if t.elapsed() < Duration::from_millis(min_gap_ms) {
                return;
            }
        }
        *last = Some(Instant::now());
    }
    request_uia_refresh_throttled(60);
    post_ime_sync();
}

/// 判断语言 ID 是否为中文（简/繁/港澳/新加坡）。
pub fn is_chinese_lang(lang_id: u16) -> bool {
    matches!(lang_id, 0x0804 | 0x0404 | 0x0C04 | 0x1004 | 0x1404)
}

fn language_name(lang_id: u32) -> String {
    unsafe {
        let mut buf = [0u16; 96];
        if GetLocaleInfoW(lang_id, LOCALE_SLANGUAGE, Some(&mut buf)) > 0 {
            let s = from_wide(&buf);
            if !s.is_empty() {
                return s;
            }
        }
    }
    format!("{lang_id:04X}")
}

fn localized_display_name(lang_id: u16) -> String {
    unsafe {
        let mut buf = [0u16; 96];
        if GetLocaleInfoW(lang_id as u32, LOCALE_SLOCALIZEDDISPLAYNAME, Some(&mut buf)) > 0 {
            let s = from_wide(&buf);
            if !s.is_empty() {
                return s;
            }
        }
    }
    language_name(lang_id as u32)
}

pub fn language_tag(lang_id: u32) -> String {
    match lang_id & 0xFFFF {
        0x0804 | 0x0404 | 0x0C04 | 0x1004 | 0x1404 => "中".into(),
        0x0409 | 0x0809 | 0x0C09 | 0x1009 | 0x1409 | 0x1809 | 0x1C09 | 0x2009 | 0x2409 => "英".into(),
        0x0411 => "日".into(),
        0x0412 => "한".into(),
        id => language_name(id),
    }
}

/// 穿透 UWP `ApplicationFrameWindow` 并读取线程当前聚焦控件句柄与所属输入线程。
pub fn resolve_ime_target(fg: HWND) -> (HWND, u32, HWND) {
    unsafe {
        if fg.0.is_null() || !IsWindow(fg).as_bool() {
            return (HWND::default(), GetCurrentThreadId(), HWND::default());
        }
        let target_win = unwrap_uwp_window(fg);
        let tid = GetWindowThreadProcessId(target_win, None);
        if tid == 0 {
            return (target_win, GetCurrentThreadId(), target_win);
        }
        let mut gti = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut gti).is_ok()
            && !gti.hwndFocus.0.is_null()
            && IsWindow(gti.hwndFocus).as_bool()
        {
            let ftid = GetWindowThreadProcessId(gti.hwndFocus, None);
            return (gti.hwndFocus, if ftid != 0 { ftid } else { tid }, target_win);
        }
        (target_win, tid, target_win)
    }
}

fn unwrap_uwp_window(hwnd: HWND) -> HWND {
    if class_name(hwnd) != "ApplicationFrameWindow" {
        return hwnd;
    }
    struct Probe {
        host_pid: u32,
        core: HWND,
        fallback: HWND,
    }
    unsafe extern "system" fn enum_child(child: HWND, lparam: LPARAM) -> BOOL {
        let probe = &mut *(lparam.0 as *mut Probe);
        let mut cpid = 0u32;
        GetWindowThreadProcessId(child, Some(&mut cpid));
        if cpid != 0 && cpid != probe.host_pid {
            if class_name(child) == "Windows.UI.Core.CoreWindow" {
                probe.core = child;
                return BOOL::from(false);
            }
            if probe.fallback.0.is_null() {
                probe.fallback = child;
            }
        }
        BOOL::from(true)
    }
    let mut host_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut host_pid));
    }
    let mut probe = Probe {
        host_pid,
        core: HWND::default(),
        fallback: HWND::default(),
    };
    unsafe {
        let _ = EnumChildWindows(hwnd, Some(enum_child), LPARAM(&mut probe as *mut Probe as isize));
    }
    if !probe.core.0.is_null() {
        probe.core
    } else if !probe.fallback.0.is_null() {
        probe.fallback
    } else {
        hwnd
    }
}

fn default_ime_wnd(focus: HWND, top: HWND) -> HWND {
    unsafe {
        if !focus.0.is_null() {
            let ime = ImmGetDefaultIMEWnd(focus);
            if !ime.is_invalid() {
                return ime;
            }
        }
        if !top.0.is_null() && top != focus {
            let ime = ImmGetDefaultIMEWnd(top);
            if !ime.is_invalid() {
                return ime;
            }
        }
    }
    HWND::default()
}

fn send_ime_control(ime_wnd: HWND, cmd: usize, arg: isize) -> Option<usize> {
    if ime_wnd.is_invalid() {
        return None;
    }
    let mut res = 0usize;
    let ok = unsafe {
        SendMessageTimeoutW(
            ime_wnd,
            WM_IME_CONTROL_MSG,
            WPARAM(cmd),
            LPARAM(arg),
            SMTO_ABORTIFHUNG,
            100,
            Some(&mut res),
        )
    };
    (ok.0 != 0).then_some(res)
}

/// 根据 `IMC_GETOPENSTATUS` 与 `IMC_GETCONVERSIONMODE` 结果判定是否处于中文原生输入模式。
pub fn eval_ime_native(open_status: Option<usize>, conv_mode: Option<usize>) -> Option<bool> {
    if open_status == Some(0) {
        return Some(false);
    }
    if let Some(conv) = conv_mode {
        return Some((conv & IME_CMODE_NATIVE.0 as usize) != 0);
    }
    open_status.map(|open| open != 0)
}

/// 判断目标窗口是否为空句柄、已销毁或无输入焦点的桌面/任务栏壳层窗口。
pub fn is_non_text_window(hwnd: HWND) -> bool {
    if hwnd.0.is_null() || !unsafe { IsWindow(hwnd).as_bool() } {
        return true;
    }
    matches!(
        class_name(hwnd).as_str(),
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    )
}

/// 结合 WM_IME_CONTROL、任务栏 UIA 模式与最近操作缓存仲裁真实的中英文模式。
pub fn resolve_native_mode(inp: NativeProbeInput) -> Option<bool> {
    if let Some(manual) = inp.manual_native {
        if !inp.uia_newer_than_manual {
            return Some(manual);
        }
    }
    if inp.non_text_target || inp.uia_mode == UiaImeMode::Disabled {
        match inp.uia_mode {
            UiaImeMode::Chinese => return Some(true),
            UiaImeMode::English => return Some(false),
            UiaImeMode::Disabled | UiaImeMode::Unknown => {
                // 无文本输入上下文时不能仅因 OpenStatus=0 误判英文，优先参考 ConversionMode 与最近已确认状态
                if inp
                    .imm_conv
                    .is_some_and(|c| (c & IME_CMODE_NATIVE.0 as usize) != 0)
                {
                    return Some(true);
                }
                return inp.last_known_native;
            }
        }
    }
    if inp.imm_recently_changed {
        if let Some(v) = inp.imm_eval {
            return Some(v);
        }
    }
    match inp.uia_mode {
        UiaImeMode::Chinese => Some(true),
        UiaImeMode::English => Some(false),
        UiaImeMode::Disabled | UiaImeMode::Unknown => inp.imm_eval.or(inp.last_known_native),
    }
}

fn read_imm_open_and_conv(focus: HWND, tid: u32, top: HWND) -> (Option<usize>, Option<usize>) {
    let ime_wnd = default_ime_wnd(focus, top);
    if !ime_wnd.is_invalid() {
        let open = send_ime_control(ime_wnd, IMC_GETOPENSTATUS, 0);
        let conv = send_ime_control(ime_wnd, IMC_GETCONVERSIONMODE, 0);
        if open.is_some() || conv.is_some() {
            return (open, conv);
        }
    }
    // 仅同线程回退到 ImmGetContext（如本进程自测窗口）
    unsafe {
        if tid == GetCurrentThreadId() && !focus.0.is_null() {
            let ctx = ImmGetContext(focus);
            if !ctx.is_invalid() {
                let open = ImmGetOpenStatus(ctx).as_bool();
                let mut conv = IME_CONVERSION_MODE(0);
                let ok = ImmGetConversionStatus(ctx, Some(&mut conv), None).as_bool();
                let _ = ImmReleaseContext(focus, ctx);
                return (Some(usize::from(open)), ok.then_some(conv.0 as usize));
            }
        }
    }
    (None, None)
}

fn query_native_with_uia(fg: HWND, uia: &UiaImeSnapshot) -> Option<bool> {
    let (focus, tid, top) = resolve_ime_target(fg);
    let non_text = is_non_text_window(fg);
    let (imm_open, imm_conv) = read_imm_open_and_conv(focus, tid, top);
    let imm_eval = eval_ime_native(imm_open, imm_conv);

    let fg_key = fg.0 as isize;
    let imm_recently_changed = if !non_text && imm_eval.is_some() {
        let mut guard = LAST_IMM_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let next = match *guard {
            Some(prev) if prev.fg_hwnd == fg_key && prev.tid == tid => {
                if prev.eval.is_some() && prev.eval != imm_eval {
                    request_uia_refresh();
                    ImmTrackState {
                        fg_hwnd: fg_key,
                        tid,
                        eval: imm_eval,
                        changed_at: Some(now),
                    }
                } else {
                    ImmTrackState {
                        eval: imm_eval,
                        ..prev
                    }
                }
            }
            _ => {
                request_uia_refresh_throttled(60);
                ImmTrackState {
                    fg_hwnd: fg_key,
                    tid,
                    eval: imm_eval,
                    changed_at: None,
                }
            }
        };
        *guard = Some(next);
        next.changed_at.is_some_and(|ch| {
            ch.elapsed() < Duration::from_millis(350)
                && uia.updated_at.is_none_or(|ut| ut < ch)
        })
    } else {
        false
    };

    let manual_info = LAST_MANUAL_NATIVE.lock().ok().and_then(|mut g| {
        let (val, clicked_at, uia_at_click) = (*g)?;
        if clicked_at.elapsed() >= Duration::from_millis(500) {
            *g = None;
            return None;
        }
        Some((val, clicked_at, uia_at_click))
    });
    let (manual_native, uia_newer_than_manual) = match manual_info {
        Some((val, clicked_at, uia_at_click)) => {
            let newer = match (uia.updated_at, uia_at_click) {
                (Some(cur_t), Some(old_t)) => {
                    cur_t > old_t && uia.mode != UiaImeMode::Unknown && cur_t >= clicked_at
                }
                (Some(cur_t), None) => cur_t >= clicked_at && uia.mode != UiaImeMode::Unknown,
                _ => false,
            };
            let matched_uia = (val && uia.mode == UiaImeMode::Chinese)
                || (!val && uia.mode == UiaImeMode::English);
            (Some(val), newer || matched_uia)
        }
        None => (None, false),
    };

    let last_known_native = LAST_KNOWN_NATIVE.lock().ok().and_then(|g| *g);
    let res = resolve_native_mode(NativeProbeInput {
        non_text_target: non_text,
        imm_conv,
        imm_eval,
        imm_recently_changed,
        uia_mode: uia.mode,
        uia_newer_than_manual,
        manual_native,
        last_known_native,
    });

    if let Some(v) = res {
        if !non_text && uia.mode != UiaImeMode::Disabled {
            if let Ok(mut g) = LAST_KNOWN_NATIVE.lock() {
                *g = Some(v);
            }
        }
    }
    res
}

/// 跨进程查询目标窗口当前是否处于中文原生模式（`None` 表示目标拒绝或无有效输入上下文）。
#[cfg(test)]
pub fn query_ime_native(fg: HWND) -> Option<bool> {
    let uia = get_uia_snapshot(100, false);
    query_native_with_uia(fg, &uia)
}

/// 桌面等无文本焦点时，使用会话档案的语言，避免取到 WinDock 线程的布局。
fn resolve_cur_chinese(non_text: bool, lang: u16, uia: &UiaImeSnapshot) -> bool {
    if non_text {
        if let Some(profile) = uia.session_profile {
            return is_chinese_lang(profile.langid);
        }
        if uia.raw.valid {
            if let Some(chinese) = parse_uia_switcher_chinese(&uia.raw.switcher_name) {
                return chinese;
            }
        }
    }
    is_chinese_lang(lang)
}

/// 顶部栏输入法徽章短标签：中文布局按实时转换状态返回「中/英」，其他语言返回简标。
pub fn ime_label(fg: HWND) -> String {
    let uia = get_uia_snapshot(100, false);
    let (_, tid, _) = resolve_ime_target(fg);
    let hkl = unsafe { GetKeyboardLayout(tid) };
    let lang = (hkl.0 as u32 & 0xFFFF) as u16;
    let non_text = is_non_text_window(fg);
    let cur_chinese = resolve_cur_chinese(non_text, lang, &uia);
    if cur_chinese {
        return match query_native_with_uia(fg, &uia) {
            Some(false) => "英".into(),
            Some(true) | None => "中".into(),
        };
    }
    let label_lang = if non_text {
        uia.session_profile.map_or(lang, |profile| profile.langid)
    } else {
        lang
    };
    if non_text && is_chinese_lang(label_lang) {
        return "英".into();
    }
    language_tag(label_lang as u32)
}

/// 顶部栏输入法悬停提示与状态文本（如「微信输入法 · 中文模式」）。
pub fn ime_tooltip_text(fg: HWND) -> String {
    let state = query_ime_state(fg);
    if state.active_name.is_empty() {
        return if state.cur_chinese {
            if state.native { "中文模式" } else { "英文模式" }.into()
        } else {
            ime_label(fg)
        };
    }
    if state.cur_chinese {
        let mode = if state.native { "中文模式" } else { "英文模式" };
        format!("{} · {mode}", state.active_name)
    } else {
        state.active_name
    }
}

/// 切换目标窗口的输入法中英文转换模式（同时协调 ConversionMode 与 OpenStatus 兼容微软拼音和微信输入法）。
pub fn set_ime_native(fg: HWND, native: bool) -> bool {
    let effective_fg = if !fg.0.is_null() && unsafe { IsWindow(fg).as_bool() } {
        fg
    } else {
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }
    };
    let (focus, tid, top) = resolve_ime_target(effective_fg);
    let ime_wnd = default_ime_wnd(focus, top);
    if ime_wnd.is_invalid() {
        return false;
    }

    let cur_conv = send_ime_control(ime_wnd, IMC_GETCONVERSIONMODE, 0);
    let ok = if native {
        // 切中文模式：先确保输入法打开，再置位 NATIVE（若原模式为 0 则补充中文标点位）
        let open_ok = send_ime_control(ime_wnd, IMC_SETOPENSTATUS, 1).is_some();
        let target_conv = match cur_conv {
            Some(c) if c != 0 => c | IME_CMODE_NATIVE.0 as usize,
            _ => (IME_CMODE_NATIVE.0 | IME_CMODE_SYMBOL.0) as usize,
        };
        let conv_ok = send_ime_control(ime_wnd, IMC_SETCONVERSIONMODE, target_conv as isize).is_some();
        open_ok || conv_ok
    } else {
        // 切英文模式：优先清零转换模式保持微软拼音 Shift 可逆；若目标仍报中文则再关闭 OpenStatus（兼容微信输入法等）
        let target_conv = cur_conv.unwrap_or(0)
            & !((IME_CMODE_NATIVE.0 | IME_CMODE_KATAKANA.0 | IME_CMODE_SYMBOL.0) as usize);
        let conv_ok = send_ime_control(ime_wnd, IMC_SETCONVERSIONMODE, target_conv as isize).is_some();
        let open_after = send_ime_control(ime_wnd, IMC_GETOPENSTATUS, 0);
        let conv_after = send_ime_control(ime_wnd, IMC_GETCONVERSIONMODE, 0);
        let open_ok = if eval_ime_native(open_after, conv_after) == Some(true) {
            send_ime_control(ime_wnd, IMC_SETOPENSTATUS, 0).is_some()
        } else {
            false
        };
        conv_ok || open_ok
    };

    // 同线程回退（单元测试或自身窗口）：同步 IMM 上下文状态
    unsafe {
        if tid == GetCurrentThreadId() && !focus.0.is_null() {
            let ctx = ImmGetContext(focus);
            if !ctx.is_invalid() {
                if native {
                    let _ = ImmSetOpenStatus(ctx, true);
                    let target_conv = match cur_conv {
                        Some(c) if c != 0 => c as u32 | IME_CMODE_NATIVE.0,
                        _ => IME_CMODE_NATIVE.0 | IME_CMODE_SYMBOL.0,
                    };
                    let _ = ImmSetConversionStatus(ctx, IME_CONVERSION_MODE(target_conv), Default::default());
                } else {
                    let _ = ImmSetConversionStatus(ctx, IME_CONVERSION_MODE(0), Default::default());
                    if eval_ime_native(
                        Some(usize::from(ImmGetOpenStatus(ctx).as_bool())),
                        Some(0),
                    ) == Some(true)
                    {
                        let _ = ImmSetOpenStatus(ctx, false);
                    }
                }
                let _ = ImmReleaseContext(focus, ctx);
            }
        }
    }

    if ok {
        let uia_ts = get_uia_snapshot(0, false).updated_at;
        if let Ok(mut g) = LAST_KNOWN_NATIVE.lock() {
            *g = Some(native);
        }
        if let Ok(mut g) = LAST_MANUAL_NATIVE.lock() {
            *g = Some((native, Instant::now(), uia_ts));
        }
        if let Ok(mut g) = LAST_IMM_STATE.lock() {
            *g = Some(ImmTrackState {
                fg_hwnd: effective_fg.0 as isize,
                tid,
                eval: Some(native),
                changed_at: None,
            });
        }
        request_uia_refresh();
    }

    ok
}

// ---------- 注册表与 TSF 输入法列表枚举 ----------

struct RegKey(HKEY);
impl Drop for RegKey {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn open_key(root: HKEY, sub: &str) -> Option<RegKey> {
    let w = wide(sub);
    let mut key = HKEY::default();
    unsafe {
        RegOpenKeyExW(root, PCWSTR(w.as_ptr()), 0, KEY_READ, &mut key)
            .ok()
            .ok()?;
    }
    Some(RegKey(key))
}

fn reg_string(key: HKEY, child: Option<&str>, name: &str) -> Option<String> {
    let child_w = child.map(wide);
    let child_ptr = child_w.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    let name_w = wide(name);
    let mut buf = [0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    unsafe {
        RegGetValueW(
            key,
            child_ptr,
            PCWSTR(name_w.as_ptr()),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .ok()
        .ok()?;
    }
    Some(from_wide(&buf[..(size as usize / 2)]))
}

fn reg_dword(key: HKEY, child: Option<&str>, name: &str) -> Option<u32> {
    let child_w = child.map(wide);
    let child_ptr = child_w.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    let name_w = wide(name);
    let mut data = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    unsafe {
        RegGetValueW(
            key,
            child_ptr,
            PCWSTR(name_w.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut data as *mut u32).cast()),
            Some(&mut size),
        )
        .ok()
        .ok()?;
    }
    Some(data)
}

fn enum_subkeys(key: HKEY) -> Vec<String> {
    let mut out = Vec::new();
    for idx in 0..128 {
        let mut buf = [0u16; 128];
        let mut len = buf.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(
                key,
                idx,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
                None,
                PWSTR::null(),
                None,
                None,
            )
        };
        if status.0 != 0 {
            break;
        }
        out.push(from_wide(&buf[..len as usize]));
    }
    out.sort();
    out
}

/// 解析 `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}` 形式的 GUID 字符串。
pub fn parse_guid(text: &str) -> Option<GUID> {
    let hex: String = text
        .trim()
        .trim_matches(['{', '}'])
        .chars()
        .filter(|&c| c != '-')
        .collect();
    if hex.len() != 32 {
        return None;
    }
    let d1 = u32::from_str_radix(&hex[0..8], 16).ok()?;
    let d2 = u16::from_str_radix(&hex[8..12], 16).ok()?;
    let d3 = u16::from_str_radix(&hex[12..16], 16).ok()?;
    let mut d4 = [0u8; 8];
    for (i, slot) in d4.iter_mut().enumerate() {
        let off = 16 + i * 2;
        *slot = u8::from_str_radix(&hex[off..off + 2], 16).ok()?;
    }
    Some(GUID::from_values(d1, d2, d3, d4))
}

fn format_guid(g: &GUID) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

/// 解析 `InputMethodOverride` 格式字符串，如 `"0804:{CLSID}{PROFILE}"` 或 `"0409:00000409"`。
pub fn parse_input_tip_override(text: &str) -> Option<(u16, Option<(GUID, GUID)>, Option<u32>)> {
    let trimmed = text.trim();
    let (lang_hex, rest) = trimmed.split_once(':')?;
    let langid = u16::from_str_radix(lang_hex.trim(), 16).ok()?;
    if rest.starts_with('{') {
        let mid = rest.find('}')?;
        let clsid = parse_guid(&rest[..=mid])?;
        let prof = parse_guid(&rest[mid + 1..])?;
        Some((langid, Some((clsid, prof)), None))
    } else {
        let klid = u32::from_str_radix(rest.trim(), 16).ok()?;
        Some((langid, None, Some(klid)))
    }
}

fn resolve_indirect_string(raw: &str) -> String {
    if !raw.starts_with('@') {
        return raw.to_string();
    }
    let w = wide(raw);
    let mut out = [0u16; 256];
    unsafe {
        if SHLoadIndirectString(PCWSTR(w.as_ptr()), &mut out, None).is_ok() {
            let s = from_wide(&out);
            if !s.is_empty() {
                return s;
            }
        }
    }
    String::new()
}

fn tip_display_name(
    profs: Option<&ITfInputProcessorProfiles>,
    langid: u16,
    clsid: &GUID,
    profile: &GUID,
) -> String {
    if let Some(p) = profs {
        if let Ok(bstr) = unsafe { p.GetLanguageProfileDescription(clsid, langid, profile) } {
            let s = bstr.to_string();
            if !s.trim().is_empty() {
                return s;
            }
        }
    }
    let path = format!(
        "SOFTWARE\\Microsoft\\CTF\\TIP\\{}\\LanguageProfile\\0x{:08x}\\{}",
        format_guid(clsid),
        langid as u32,
        format_guid(profile)
    );
    if let Some(k) = open_key(HKEY_LOCAL_MACHINE, &path) {
        if let Some(disp) = reg_string(k.0, None, "Display Description") {
            let resolved = resolve_indirect_string(&disp);
            if !resolved.is_empty() {
                return resolved;
            }
        }
        if let Some(desc) = reg_string(k.0, None, "Description") {
            if !desc.trim().is_empty() {
                return desc;
            }
        }
    }
    localized_display_name(langid)
}

fn keyboard_layout_display_name(langid: u16, hkl: isize) -> String {
    let lang_name = localized_display_name(langid);
    let dev = ((hkl as usize) >> 16) as u16;
    let klid = if dev != 0 { dev as u32 } else { langid as u32 };
    let path = format!("SYSTEM\\CurrentControlSet\\Control\\Keyboard Layouts\\{klid:08X}");
    let layout_name = open_key(HKEY_LOCAL_MACHINE, &path).and_then(|k| {
        reg_string(k.0, None, "Layout Display Name")
            .map(|s| resolve_indirect_string(&s))
            .filter(|s| !s.is_empty())
            .or_else(|| reg_string(k.0, None, "Layout Text").filter(|s| !s.is_empty()))
    });
    match layout_name {
        Some(ln) if !lang_name.contains(&ln) => format!("{lang_name} - {ln}"),
        _ => lang_name,
    }
}

fn is_tip_enabled(
    profs: Option<&ITfInputProcessorProfiles>,
    langid: u16,
    clsid: &GUID,
    profile: &GUID,
) -> bool {
    if let Some(p) = profs {
        if let Ok(en) = unsafe { p.IsEnabledLanguageProfile(clsid, langid, profile) } {
            return en.as_bool();
        }
    }
    let user_path = format!(
        "Software\\Microsoft\\CTF\\TIP\\{}\\LanguageProfile\\0x{:08x}\\{}",
        format_guid(clsid),
        langid as u32,
        format_guid(profile)
    );
    if let Some(k) = open_key(HKEY_CURRENT_USER, &user_path) {
        if let Some(en) = reg_dword(k.0, None, "Enable") {
            return en != 0;
        }
    }
    true
}

fn read_ctf_assembly_active(langid: u16) -> Option<ActiveTipCache> {
    let path = format!(
        "Software\\Microsoft\\CTF\\Assemblies\\0x{:08x}\\{}",
        langid as u32, KEYBOARD_CAT_STR
    );
    let k = open_key(HKEY_CURRENT_USER, &path)?;
    let def_str = reg_string(k.0, None, "Default").unwrap_or_default();
    let prof_str = reg_string(k.0, None, "Profile").unwrap_or_default();
    let hkl = reg_dword(k.0, None, "KeyboardLayout").unwrap_or(0) as isize;
    let clsid = parse_guid(&def_str).unwrap_or_else(GUID::zeroed);
    let guid_profile = parse_guid(&prof_str).unwrap_or_else(GUID::zeroed);
    if clsid != GUID::zeroed() && guid_profile != GUID::zeroed() {
        return Some(ActiveTipCache {
            langid,
            clsid,
            guid_profile,
            hkl,
            is_tip: true,
        });
    }
    if hkl != 0 {
        return Some(ActiveTipCache {
            langid,
            clsid: GUID::zeroed(),
            guid_profile: GUID::zeroed(),
            hkl,
            is_tip: false,
        });
    }
    None
}

fn read_sort_order_items(profs: Option<&ITfInputProcessorProfiles>) -> Vec<ImeLayoutItem> {
    let mut out = Vec::new();
    let mut langs = Vec::new();
    if let Some(k) = open_key(HKEY_CURRENT_USER, "Software\\Microsoft\\CTF\\SortOrder\\Language") {
        for idx in 0..32 {
            let val_name = format!("{idx:08}");
            let Some(hex) = reg_string(k.0, None, &val_name) else {
                break;
            };
            if let Ok(v) = u32::from_str_radix(hex.trim(), 16) {
                let lid = (v & 0xFFFF) as u16;
                if lid != 0 && !langs.contains(&lid) {
                    langs.push(lid);
                }
            }
        }
    }
    for langid in langs {
        let base = format!(
            "Software\\Microsoft\\CTF\\SortOrder\\AssemblyItem\\0x{:08x}\\{}",
            langid as u32, KEYBOARD_CAT_STR
        );
        let Some(ak) = open_key(HKEY_CURRENT_USER, &base) else {
            continue;
        };
        for sub in enum_subkeys(ak.0) {
            let Some(sk) = open_key(ak.0, &sub) else {
                continue;
            };
            let clsid = reg_string(sk.0, None, "CLSID")
                .as_deref()
                .and_then(parse_guid)
                .unwrap_or_else(GUID::zeroed);
            let guid_profile = reg_string(sk.0, None, "Profile")
                .as_deref()
                .and_then(parse_guid)
                .unwrap_or_else(GUID::zeroed);
            let hkl = reg_dword(sk.0, None, "KeyboardLayout").unwrap_or(0) as isize;
            if clsid != GUID::zeroed() && guid_profile != GUID::zeroed() {
                if !is_tip_enabled(profs, langid, &clsid, &guid_profile) {
                    continue;
                }
                let name = tip_display_name(profs, langid, &clsid, &guid_profile);
                out.push(ImeLayoutItem {
                    is_tip: true,
                    langid,
                    clsid,
                    guid_profile,
                    hkl,
                    name,
                    is_chinese: is_chinese_lang(langid),
                    active: false,
                });
            } else if hkl != 0 {
                let name = keyboard_layout_display_name(langid, hkl);
                out.push(ImeLayoutItem {
                    is_tip: false,
                    langid,
                    clsid: GUID::zeroed(),
                    guid_profile: GUID::zeroed(),
                    hkl,
                    name,
                    is_chinese: is_chinese_lang(langid),
                    active: false,
                });
            }
        }
    }
    out
}

fn push_unique_item(list: &mut Vec<ImeLayoutItem>, item: ImeLayoutItem) {
    let exists = list.iter().any(|it| {
        if item.is_tip {
            it.is_tip && it.langid == item.langid && it.clsid == item.clsid && it.guid_profile == item.guid_profile
        } else {
            !it.is_tip && it.hkl == item.hkl
        }
    });
    if !exists {
        list.push(item);
    }
}

/// 查询当前系统的全部已启用输入法/键盘布局、当前活跃项及中英模式状态（优先使用后台缓存的 UIA 快照）。
pub fn query_ime_state(fg: HWND) -> ImeStateSnapshot {
    query_ime_state_inner(fg, false)
}

/// 强制向后台发起一次即时 UIA 采集后查询当前输入法状态（适用于用户展开下拉面板时刻）。
pub fn query_ime_state_fresh(fg: HWND) -> ImeStateSnapshot {
    query_ime_state_inner(fg, true)
}

fn query_ime_state_inner(fg: HWND, refresh_uia: bool) -> ImeStateSnapshot {
    ensure_tsf_thread(false);
    let uia = get_uia_snapshot(if refresh_uia { 60 } else { 100 }, refresh_uia);
    let (_, focus_tid, _) = resolve_ime_target(fg);
    let active_hkl = unsafe { GetKeyboardLayout(focus_tid) };
    let active_lang = (active_hkl.0 as u32 & 0xFFFF) as u16;
    let non_text = is_non_text_window(fg);
    let mut cur_chinese = resolve_cur_chinese(non_text, active_lang, &uia);
    let mut native = if cur_chinese {
        query_native_with_uia(fg, &uia).unwrap_or(true)
    } else {
        false
    };

    unsafe {
        let mgr: Option<ITfInputProcessorProfileMgr> =
            CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER).ok();
        let profs: Option<ITfInputProcessorProfiles> = mgr
            .as_ref()
            .and_then(|m| m.cast::<ITfInputProcessorProfiles>().ok())
            .or_else(|| CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER).ok());

        // 先按 Windows SortOrder 获取标准用户排序列表，再补充 EnumProfiles(0) 返回的其余已启用项
        let mut items = read_sort_order_items(profs.as_ref());
        let mut enum_raw: Vec<TF_INPUTPROCESSORPROFILE> = Vec::new();
        let mut tsf_active: Option<TF_INPUTPROCESSORPROFILE> = None;

        if let Some(m) = mgr.as_ref() {
            let mut active = TF_INPUTPROCESSORPROFILE::default();
            if m.GetActiveProfile(&GUID_TFCAT_TIP_KEYBOARD, &mut active).is_ok() {
                tsf_active = Some(active);
            }
            if let Ok(en) = m.EnumProfiles(0) {
                let mut buf = [TF_INPUTPROCESSORPROFILE::default(); 1];
                let mut fetched = 0u32;
                while en.Next(&mut buf, &mut fetched).is_ok() && fetched > 0 {
                    enum_raw.push(buf[0]);
                }
            }
        }

        // 记录已有 TIP 的语言集合，避免把用于承载 TSF 的虚拟占位 HKL 重复列出
        let mut tip_langs: HashSet<u16> = items
            .iter()
            .filter(|it| it.is_tip)
            .map(|it| it.langid)
            .collect();
        for p in &enum_raw {
            if (p.dwFlags & TF_IPP_FLAG_ENABLED) != 0
                && p.dwProfileType == TF_PROFILETYPE_INPUTPROCESSOR
                && p.catid == GUID_TFCAT_TIP_KEYBOARD
                && p.clsid != GUID::zeroed()
            {
                tip_langs.insert(p.langid);
            }
        }

        for p in &enum_raw {
            if (p.dwFlags & TF_IPP_FLAG_ENABLED) == 0 {
                continue;
            }
            if p.dwProfileType == TF_PROFILETYPE_INPUTPROCESSOR
                && p.catid == GUID_TFCAT_TIP_KEYBOARD
                && p.clsid != GUID::zeroed()
            {
                let name = tip_display_name(profs.as_ref(), p.langid, &p.clsid, &p.guidProfile);
                push_unique_item(
                    &mut items,
                    ImeLayoutItem {
                        is_tip: true,
                        langid: p.langid,
                        clsid: p.clsid,
                        guid_profile: p.guidProfile,
                        hkl: p.hkl.0 as isize,
                        name,
                        is_chinese: is_chinese_lang(p.langid),
                        active: false,
                    },
                );
            } else if p.dwProfileType == TF_PROFILETYPE_KEYBOARDLAYOUT
                && (p.dwFlags & TF_IPP_FLAG_SUBSTITUTEDBYINPUTPROCESSOR) == 0
                && p.hkl.0 as isize != 0
            {
                let hkl_val = p.hkl.0 as isize;
                let low = (hkl_val as u32 & 0xFFFF) as u16;
                let high = ((hkl_val as u32 >> 16) & 0xFFFF) as u16;
                // 若该语言下存在 TSF 输入法且当前仅为同号占位布局（如 0x08040804），则跳过
                if tip_langs.contains(&p.langid) && low == p.langid && high == p.langid {
                    continue;
                }
                let name = keyboard_layout_display_name(p.langid, hkl_val);
                push_unique_item(
                    &mut items,
                    ImeLayoutItem {
                        is_tip: false,
                        langid: p.langid,
                        clsid: GUID::zeroed(),
                        guid_profile: GUID::zeroed(),
                        hkl: hkl_val,
                        name,
                        is_chinese: is_chinese_lang(p.langid),
                        active: false,
                    },
                );
            }
        }

        // 若仍为空（极端隔离环境），回退到 GetKeyboardLayoutList
        if items.is_empty() {
            let count = GetKeyboardLayoutList(None);
            let mut list = vec![HKL::default(); count.max(0) as usize];
            if count > 0 {
                let _ = GetKeyboardLayoutList(Some(&mut list));
            }
            for hkl in list {
                let lang = (hkl.0 as u32 & 0xFFFF) as u16;
                let name = keyboard_layout_display_name(lang, hkl.0 as isize);
                push_unique_item(
                    &mut items,
                    ImeLayoutItem {
                        is_tip: false,
                        langid: lang,
                        clsid: GUID::zeroed(),
                        guid_profile: GUID::zeroed(),
                        hkl: hkl.0 as isize,
                        name,
                        is_chinese: is_chinese_lang(lang),
                        active: false,
                    },
                );
            }
        }

        // 监测系统任务栏 InputSwitcher 变更：外部按 Ctrl+Shift 切换后立刻使过期的本地缓存失效
        let uia_changed = if uia.raw.valid && !uia.raw.switcher_name.is_empty() {
            let mut seen = LAST_UIA_SWITCHER.lock().unwrap_or_else(|e| e.into_inner());
            if seen.as_deref() != Some(uia.raw.switcher_name.as_str()) {
                let had_prev = seen.is_some();
                *seen = Some(uia.raw.switcher_name.clone());
                if had_prev {
                    if let Ok(mut g) = LAST_TSF_ACTIVE.lock() {
                        *g = None;
                    }
                    if let Ok(mut mg) = LAST_MANUAL_PROFILE.lock() {
                        if mg
                            .as_ref()
                            .is_some_and(|m| m.at.elapsed() > Duration::from_millis(80))
                        {
                            *mg = None;
                        }
                    }
                }
                had_prev
            } else {
                false
            }
        } else {
            false
        };

        // 注册表记录变化时，清除本地 TSF 事件缓存。
        let cur_asm = read_ctf_assembly_active(active_lang);
        if let Some(asm_val) = cur_asm {
            if let Ok(mut seen) = LAST_SEEN_ASSEMBLY.lock() {
                if *seen != Some(asm_val) {
                    if seen.is_some() {
                        if let Ok(mut guard) = LAST_TSF_ACTIVE.lock() {
                            *guard = None;
                        }
                    }
                    *seen = Some(asm_val);
                }
            }
        }

        // 优先采用短时手动操作反馈和后台会话档案，再使用任务栏文字及旧系统的回退来源。
        let mut matched_active = false;
        if let Ok(mut mg) = LAST_MANUAL_PROFILE.lock() {
            if let Some(manual) = mg.clone() {
                let expired = manual.at.elapsed() >= Duration::from_millis(500);
                let uia_moved = uia.raw.valid
                    && !uia.raw.switcher_name.is_empty()
                    && uia.raw.switcher_name != manual.uia_at_switch;
                // 系统已确认一次变化后结束宽限，随后外部切回也能立即跟随。
                let session_moved = uia.session_profile.is_some()
                    && uia.session_profile != manual.session_at_switch;
                if expired || uia_moved || session_moved {
                    *mg = None;
                } else if let Some(item) = items.iter_mut().find(|item| manual.cache.matches(item)) {
                    item.active = true;
                    matched_active = true;
                }
            }
        }

        if !matched_active {
            if let Some(profile) = uia
                .session_profile
                .filter(|profile| non_text || profile.langid == active_lang)
            {
                if let Some(item) = items.iter_mut().find(|item| profile.matches(item)) {
                    item.active = true;
                    matched_active = true;
                }
            }
        }

        if !matched_active && uia.raw.valid && !uia.raw.switcher_name.is_empty() {
            if let Some(idx) = match_profile_by_uia_name(&items, &uia.raw.switcher_name) {
                if non_text || items[idx].langid == active_lang || uia_changed {
                    items[idx].active = true;
                    matched_active = true;
                    if non_text && items[idx].is_chinese != cur_chinese {
                        cur_chinese = items[idx].is_chinese;
                        native = if cur_chinese {
                            query_native_with_uia(fg, &uia).unwrap_or(true)
                        } else {
                            false
                        };
                    }
                } else {
                    request_uia_refresh_throttled(50);
                }
            }
        }

        if !matched_active {
            if let Some(ap) = tsf_active.filter(|p| {
                p.dwProfileType == TF_PROFILETYPE_INPUTPROCESSOR
                    && p.langid == active_lang
                    && p.clsid != GUID::zeroed()
            }) {
                for it in &mut items {
                    if it.is_tip
                        && it.langid == ap.langid
                        && it.clsid == ap.clsid
                        && it.guid_profile == ap.guidProfile
                    {
                        it.active = true;
                        matched_active = true;
                        break;
                    }
                }
            }
        }

        if !matched_active {
            if let Ok(guard) = LAST_TSF_ACTIVE.lock() {
                if let Some(cache) = *guard {
                    if cache.is_tip && cache.langid == active_lang {
                        for it in &mut items {
                            if it.is_tip
                                && it.langid == cache.langid
                                && it.clsid == cache.clsid
                                && it.guid_profile == cache.guid_profile
                            {
                                it.active = true;
                                matched_active = true;
                                break;
                            }
                        }
                    }
                }
            }
        }

        if !matched_active {
            if let Some(asm) = cur_asm {
                for it in &mut items {
                    if asm.is_tip
                        && it.is_tip
                        && it.langid == asm.langid
                        && it.clsid == asm.clsid
                        && it.guid_profile == asm.guid_profile
                    {
                        it.active = true;
                        matched_active = true;
                        break;
                    }
                }
            }
        }

        if !matched_active {
            if let Some(k) = open_key(HKEY_CURRENT_USER, "Control Panel\\International\\User Profile") {
                if let Some(ov) = reg_string(k.0, None, "InputMethodOverride") {
                    if let Some((ov_lang, Some((c, p)), _)) = parse_input_tip_override(&ov) {
                        if ov_lang == active_lang {
                            for it in &mut items {
                                if it.is_tip && it.langid == ov_lang && it.clsid == c && it.guid_profile == p {
                                    it.active = true;
                                    matched_active = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }

        if !matched_active {
            for it in &mut items {
                if !it.is_tip && (it.hkl == active_hkl.0 as isize || it.langid == active_lang) {
                    it.active = true;
                    matched_active = true;
                    break;
                }
            }
        }

        if !matched_active {
            if let Some(it) = items.iter_mut().find(|it| it.langid == active_lang) {
                it.active = true;
            } else if let Some(it) = items.first_mut() {
                it.active = true;
            }
        }

        let active_name = items
            .iter()
            .find(|it| it.active)
            .map(|it| it.name.clone())
            .unwrap_or_default();

        ImeStateSnapshot {
            items,
            native,
            cur_chinese,
            active_name,
        }
    }
}

fn find_hkl_for_lang(langid: u16, hint: isize) -> isize {
    if hint != 0 {
        return hint;
    }
    unsafe {
        let count = GetKeyboardLayoutList(None);
        let mut list = vec![HKL::default(); count.max(0) as usize];
        if count > 0 {
            let _ = GetKeyboardLayoutList(Some(&mut list));
            if let Some(h) = list.into_iter().find(|h| (h.0 as u32 & 0xFFFF) as u16 == langid) {
                return h.0 as isize;
            }
        }
    }
    (langid as isize) | ((langid as isize) << 16)
}

/// 切换系统会话与目标前景窗口的输入法（支持微信输入法 / 微软拼音等 TSF TIP 及键盘布局）。
pub fn activate_ime_profile(fg: HWND, item: &ImeLayoutItem) {
    ensure_tsf_thread(false);
    // 保存切换前的同一帧快照，用来判断系统何时确认手动切换。
    let before = get_uia_snapshot(0, false);
    let effective_fg = if !fg.0.is_null() && unsafe { IsWindow(fg).as_bool() } {
        fg
    } else {
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }
    };
    let (focus, focus_tid, top) = resolve_ime_target(effective_fg);
    let cur_lang = unsafe { (GetKeyboardLayout(focus_tid).0 as u32 & 0xFFFF) as u16 };

    let cache = ActiveTipCache {
        langid: item.langid,
        clsid: if item.is_tip { item.clsid } else { GUID::zeroed() },
        guid_profile: if item.is_tip { item.guid_profile } else { GUID::zeroed() },
        hkl: item.hkl,
        is_tip: item.is_tip,
    };
    if let Ok(mut guard) = LAST_TSF_ACTIVE.lock() {
        *guard = Some(cache);
    }
    if let Ok(mut guard) = LAST_MANUAL_PROFILE.lock() {
        *guard = Some(ManualProfileSwitch {
            cache,
            at: Instant::now(),
            uia_at_switch: before.raw.switcher_name,
            session_at_switch: before.session_profile,
        });
    }

    unsafe {
        let mgr: Option<ITfInputProcessorProfileMgr> =
            CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER).ok();
        let profs: Option<ITfInputProcessorProfiles> = mgr
            .as_ref()
            .and_then(|m| m.cast::<ITfInputProcessorProfiles>().ok())
            .or_else(|| CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER).ok());

        if item.is_tip {
            let mut switched = false;
            if let Some(m) = mgr.as_ref() {
                let flags = TF_IPPMF_FORSESSION | TF_IPPMF_DONTCARECURRENTINPUTLANGUAGE;
                if m.ActivateProfile(
                    TF_PROFILETYPE_INPUTPROCESSOR,
                    item.langid,
                    &item.clsid,
                    &item.guid_profile,
                    HKL::default(),
                    flags,
                )
                .is_ok()
                {
                    switched = true;
                } else if m
                    .ActivateProfile(
                        TF_PROFILETYPE_INPUTPROCESSOR,
                        item.langid,
                        &item.clsid,
                        &item.guid_profile,
                        HKL::default(),
                        flags | TF_IPPMF_ENABLEPROFILE,
                    )
                    .is_ok()
                {
                    switched = true;
                }
            }
            if !switched {
                if let Some(p) = profs.as_ref() {
                    if let Err(err) = p.ActivateLanguageProfile(&item.clsid, item.langid, &item.guid_profile) {
                        crate::log::log(&format!(
                            "切换输入法失败 ({}): {}",
                            item.name,
                            crate::win32::error_string(err)
                        ));
                    }
                }
            }
            // 若跨语言切换（如英文键盘 -> 中文输入法），同时向目标窗口投递语言切换请求
            if cur_lang != item.langid {
                let target_hkl = find_hkl_for_lang(item.langid, item.hkl);
                if !top.0.is_null() {
                    let _ = PostMessageW(top, WM_INPUTLANGCHANGEREQUEST, WPARAM(0), LPARAM(target_hkl));
                }
                if !focus.0.is_null() && focus != top {
                    let _ = PostMessageW(focus, WM_INPUTLANGCHANGEREQUEST, WPARAM(0), LPARAM(target_hkl));
                }
            }
        } else {
            if let Some(m) = mgr.as_ref() {
                let _ = m.ActivateProfile(
                    TF_PROFILETYPE_KEYBOARDLAYOUT,
                    item.langid,
                    &GUID::zeroed(),
                    &GUID::zeroed(),
                    HKL(item.hkl as *mut _),
                    TF_IPPMF_FORSESSION | TF_IPPMF_DONTCARECURRENTINPUTLANGUAGE,
                );
            }
            if !top.0.is_null() {
                let _ = PostMessageW(top, WM_INPUTLANGCHANGEREQUEST, WPARAM(0), LPARAM(item.hkl));
            }
            if !focus.0.is_null() && focus != top {
                let _ = PostMessageW(focus, WM_INPUTLANGCHANGEREQUEST, WPARAM(0), LPARAM(item.hkl));
            }
        }
    }

    request_uia_refresh();
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_OVERLAPPEDWINDOW};

    #[test]
    fn eval_ime_native_handles_open_status_and_conversion_bits() {
        assert_eq!(eval_ime_native(Some(0), Some(0x0401)), Some(false));
        assert_eq!(eval_ime_native(Some(1), Some(0x0401)), Some(true));
        assert_eq!(eval_ime_native(Some(1), Some(0x0000)), Some(false));
        assert_eq!(eval_ime_native(Some(1), Some(0x0400)), Some(false));
        assert_eq!(eval_ime_native(None, Some(0x0001)), Some(true));
        assert_eq!(eval_ime_native(None, Some(0x0000)), Some(false));
        assert_eq!(eval_ime_native(Some(1), None), Some(true));
        assert_eq!(eval_ime_native(None, None), None);
    }

    #[test]
    fn parse_guid_and_input_tip_override_work() {
        let g = parse_guid("{86598FB9-66A2-463E-B9C2-AEB906D477AD}").expect("valid guid");
        assert_eq!(format_guid(&g), "{86598FB9-66A2-463E-B9C2-AEB906D477AD}");

        let (lang, tip, klid) = parse_input_tip_override(
            "0804:{86598FB9-66A2-463E-B9C2-AEB906D477AD}{607FDF85-FCC8-4DBD-A365-41296F980C9C}",
        )
        .expect("tip override");
        assert_eq!(lang, 0x0804);
        assert!(tip.is_some());
        assert!(klid.is_none());

        let (lang2, tip2, klid2) = parse_input_tip_override("0409:00000409").expect("klid override");
        assert_eq!(lang2, 0x0409);
        assert!(tip2.is_none());
        assert_eq!(klid2, Some(0x00000409));
    }

    #[test]
    fn query_ime_state_enumerates_installed_tips() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
        }
        let state = query_ime_state(HWND::default());
        assert!(!state.items.is_empty(), "应至少枚举出一个系统输入法或键盘布局");
        let active_count = state.items.iter().filter(|i| i.active).count();
        assert_eq!(active_count, 1, "应恰好有一个活跃输入法项: {:?}", state.items);
        let names: Vec<&str> = state.items.iter().map(|i| i.name.as_str()).collect();
        eprintln!("enumerated ime items: {names:?}, active={:?}", state.active_name);
        // 若注册表已配置中文输入法排序项，应能解析出对应输入法名称而非仅显示语言名
        if open_key(
            HKEY_CURRENT_USER,
            "Software\\Microsoft\\CTF\\SortOrder\\AssemblyItem\\0x00000804\\{34745C63-B2F0-4784-8B67-5E12C8701A31}",
        )
        .is_some()
        {
            assert!(
                names.iter().any(|n| n.contains("微信") || n.contains("拼音")),
                "应解析出具体中文输入法名称: {names:?}"
            );
        }
    }

    #[test]
    fn inproc_edit_window_roundtrips_ime_native_toggle() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            let hwnd = CreateWindowExW(
                Default::default(),
                windows::core::w!("EDIT"),
                windows::core::w!("ime-test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                160,
                80,
                None,
                None,
                crate::win32::hinstance(),
                None,
            )
            .expect("create EDIT test window");

            let ime = ImmGetDefaultIMEWnd(hwnd);
            if !ime.is_invalid() {
                assert!(set_ime_native(hwnd, true));
                assert_eq!(query_ime_native(hwnd), Some(true));
                assert_eq!(ime_label(hwnd), "中");

                assert!(set_ime_native(hwnd, false));
                assert_eq!(query_ime_native(hwnd), Some(false));
                assert_eq!(ime_label(hwnd), "英");
            }
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    fn parse_uia_ime_mode_handles_zh_en_disabled_and_multiline() {
        assert_eq!(parse_uia_ime_mode("中文模式"), UiaImeMode::Chinese);
        assert_eq!(
            parse_uia_ime_mode("托盘输入指示器\n中文模式"),
            UiaImeMode::Chinese
        );
        assert_eq!(parse_uia_ime_mode("中"), UiaImeMode::Chinese);
        assert_eq!(parse_uia_ime_mode("英文模式"), UiaImeMode::English);
        assert_eq!(parse_uia_ime_mode("输入法模式指示器\r\n英文模式"), UiaImeMode::English);
        assert_eq!(parse_uia_ime_mode("英"), UiaImeMode::English);
        assert_eq!(parse_uia_ime_mode("已禁用输入法"), UiaImeMode::Disabled);
        assert_eq!(parse_uia_ime_mode("IME is disabled"), UiaImeMode::Disabled);
        assert_eq!(parse_uia_ime_mode(""), UiaImeMode::Unknown);
    }

    #[test]
    fn match_profile_by_uia_name_distinguishes_wetype_and_mspy() {
        let items = vec![
            ImeLayoutItem {
                is_tip: true,
                langid: 0x0804,
                clsid: GUID::zeroed(),
                guid_profile: GUID::zeroed(),
                hkl: 0x08040804,
                name: "微信输入法".into(),
                is_chinese: true,
                active: false,
            },
            ImeLayoutItem {
                is_tip: true,
                langid: 0x0804,
                clsid: GUID::zeroed(),
                guid_profile: GUID::zeroed(),
                hkl: 0x08040804,
                name: "微软拼音".into(),
                is_chinese: true,
                active: false,
            },
            ImeLayoutItem {
                is_tip: false,
                langid: 0x0409,
                clsid: GUID::zeroed(),
                guid_profile: GUID::zeroed(),
                hkl: 0x04090409,
                name: "美式键盘".into(),
                is_chinese: false,
                active: false,
            },
        ];

        assert_eq!(
            match_profile_by_uia_name(&items, "输入指示\n中文(简体)\n微软拼音"),
            Some(1)
        );
        assert_eq!(
            match_profile_by_uia_name(&items, "托盘输入指示器\r\n中文(简体)\r\n微信输入法"),
            Some(0)
        );
        assert_eq!(
            match_profile_by_uia_name(&items, "输入指示\n英语(美国)\n美式键盘"),
            Some(2)
        );
        assert_eq!(match_profile_by_uia_name(&items, "输入指示"), None);
    }

    #[test]
    fn session_profile_distinguishes_tips_with_the_same_keyboard_layout() {
        let session = ActiveTipCache {
            is_tip: true,
            langid: 0x0804,
            clsid: GUID::from_u128(1),
            guid_profile: GUID::from_u128(2),
            hkl: 0,
        };
        let mut item = ImeLayoutItem {
            is_tip: true,
            langid: session.langid,
            clsid: session.clsid,
            guid_profile: session.guid_profile,
            hkl: 0x08040804,
            name: String::new(),
            is_chinese: true,
            active: false,
        };

        // TSF 会话档案和列表条目的 HKL 可以不同，同一服务下的其他档案仍须排除。
        assert!(session.matches(&item));
        item.guid_profile = GUID::from_u128(3);
        assert!(!session.matches(&item));
        item.guid_profile = session.guid_profile;
        item.clsid = GUID::from_u128(4);
        assert!(!session.matches(&item));
    }

    #[test]
    fn resolve_native_mode_prevents_startup_false_english_and_honors_shift() {
        // 启动时桌面/无焦点窗口报 OpenStatus=0，但任务栏 UIA 已禁用且 ConversionMode 为 0：
        // 不得误判为英文（返回 None 交给默认中文或保留上次已知状态）
        assert_eq!(
            resolve_native_mode(NativeProbeInput {
                non_text_target: true,
                imm_conv: Some(0),
                imm_eval: Some(false),
                imm_recently_changed: false,
                uia_mode: UiaImeMode::Disabled,
                uia_newer_than_manual: false,
                manual_native: None,
                last_known_native: None,
            }),
            None
        );

        // 若上次已明确切到英文，再回到桌面/无焦点窗口应保持英文
        assert_eq!(
            resolve_native_mode(NativeProbeInput {
                non_text_target: true,
                imm_conv: Some(0),
                imm_eval: Some(false),
                imm_recently_changed: false,
                uia_mode: UiaImeMode::Disabled,
                uia_newer_than_manual: false,
                manual_native: None,
                last_known_native: Some(false),
            }),
            Some(false)
        );

        // 终端/浏览器窗口 IMM 报 false，但任务栏 UIA 明确显示中文模式 -> 应判中文
        assert_eq!(
            resolve_native_mode(NativeProbeInput {
                non_text_target: false,
                imm_conv: Some(0),
                imm_eval: Some(false),
                imm_recently_changed: false,
                uia_mode: UiaImeMode::Chinese,
                uia_newer_than_manual: false,
                manual_native: None,
                last_known_native: Some(false),
            }),
            Some(true)
        );

        // 同窗口内刚按 Shift（IMM 刚从 true 变 false 而 UIA 尚未跟上）-> 瞬时响应 Shift
        assert_eq!(
            resolve_native_mode(NativeProbeInput {
                non_text_target: false,
                imm_conv: Some(0),
                imm_eval: Some(false),
                imm_recently_changed: true,
                uia_mode: UiaImeMode::Chinese,
                uia_newer_than_manual: false,
                manual_native: None,
                last_known_native: Some(true),
            }),
            Some(false)
        );

        // 手动在面板点击切换，在 UIA 未追上之前优先保持手动选择
        assert_eq!(
            resolve_native_mode(NativeProbeInput {
                non_text_target: false,
                imm_conv: Some(0x0401),
                imm_eval: Some(true),
                imm_recently_changed: false,
                uia_mode: UiaImeMode::Chinese,
                uia_newer_than_manual: false,
                manual_native: Some(false),
                last_known_native: Some(true),
            }),
            Some(false)
        );
    }
}
