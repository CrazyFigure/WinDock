//! 托盘提醒（闪烁）子系统：事件驱动的起闪/停闪判定与渲染视觉。
//!
//! * 起闪：已固定图标的原生按钮被应用更新（UIA `Name` 属性变更事件）并经实时图标确认，
//!   或系统外壳报告该应用窗口正在闪烁（`HSHELL_FLASH`）；
//! * 常亮：事件静默或达到闪烁时限，仅停止动画；
//! * 清除：点击图标、看到对应应用窗口、图标注销或任务栏重建。仅由图标变化触发的提醒也可随图标恢复常态清除。
//!
//! 实测结论见 `watcher.rs` 顶部说明；只读 explorer 内存方案在 Win11 上不可用
//! （通知区已改为 XAML Islands，不存在经典 `ToolbarWindow32`），因此不实现。

pub mod state;
pub mod watcher;

pub use state::{AttentionReason, AttentionState, AttentionVisual, Outcome};
pub use watcher::{RawEvent, Target, WM_APP_ATTENTION_EVENT};

/// 读取 UIA 元素的 runtime ID：元素实例级唯一标识，与布局可见性无关。
///
/// 同名多开实例的提示文字完全相同，且 WinDock 隐藏任务栏后
/// `CurrentBoundingRectangle` 可能陈旧或退化，因此实例定位优先用它。
/// 读取失败返回空向量，调用方需退回名称/矩形匹配。
pub fn element_runtime_id(
    element: &windows::Win32::UI::Accessibility::IUIAutomationElement,
) -> Vec<i32> {
    use windows::Win32::System::Ole::{
        SafeArrayDestroy, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound,
    };
    let mut id = Vec::new();
    unsafe {
        let Ok(array) = element.GetRuntimeId() else { return id };
        if array.is_null() {
            return id;
        }
        if let (Ok(lower), Ok(upper)) = (SafeArrayGetLBound(array, 1), SafeArrayGetUBound(array, 1)) {
            for index in lower..=upper {
                let mut value = 0i32;
                if SafeArrayGetElement(array, &index, &mut value as *mut i32 as *mut _).is_ok() {
                    id.push(value);
                }
            }
        }
        // 无论读取是否完整都必须释放，避免每次事件泄漏一个 SAFEARRAY。
        let _ = SafeArrayDestroy(array);
    }
    id
}

/// 启动事件源线程。
pub fn start(main: windows::Win32::Foundation::HWND) {
    watcher::start(main);
}

/// Explorer 重建后重新建立事件订阅。
pub fn resubscribe() {
    watcher::resubscribe();
}

/// 停止事件源线程。
pub fn stop() {
    watcher::stop();
}

/// 发布当前需要关注的已固定托盘项。
pub fn update_targets(targets: Vec<Target>) {
    watcher::update_targets(targets);
}
