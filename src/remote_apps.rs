//! 远控客户端按进程文件名匹配，显示名只用于设置页和拼音排序。
//! 不纳入浏览器、后台服务或通用宿主，避免误判无关窗口。
const PRESETS: &[(&str, &str)] = &[
    ("anydesk.exe", "AnyDesk"),
    ("awesun.exe", "AweSun"),
    ("crossdesk.exe", "CrossDesk"),
    ("gameviewer.exe", "网易 GameViewer"),
    ("moonlight.exe", "Moonlight"),
    ("mremoteng.exe", "mRemoteNG"),
    ("msrdc.exe", "Microsoft 远程桌面"),
    ("mstsc.exe", "Windows 远程桌面"),
    ("nxplayer.exe", "NoMachine"),
    ("parsecd.exe", "Parsec"),
    ("raylink.exe", "RayLink"),
    ("rustdesk.exe", "RustDesk"),
    ("sunloginclient.exe", "向日葵"),
    ("sunloginremote.exe", "向日葵远程控制"),
    ("teamviewer.exe", "TeamViewer"),
    ("teamviewer_desktop.exe", "TeamViewer Desktop"),
    ("todesk.exe", "ToDesk"),
    ("todesk_remote.exe", "ToDesk Remote"),
    ("tvnviewer.exe", "TightVNC"),
    ("uuremote.exe", "UU 远程"),
    ("uuremoteclient.exe", "UU 远程客户端"),
    ("vncviewer.exe", "VNC Viewer"),
    ("wujie.exe", "无界趣连"),
];

/// 新配置直接启用所有预设。
pub fn default_apps() -> Vec<String> {
    PRESETS.iter().map(|&(exe, _)| exe.to_owned()).collect()
}

/// 旧版保存的名单未区分预设缺失和主动取消，首次升级统一补齐。
/// 只合并内置进程，保留用户添加的应用，不自动勾选普通运行窗口。
pub fn enable_presets(selected: &mut Vec<String>) {
    for &(exe, _) in PRESETS {
        if !selected.iter().any(|name| matches(name, exe)) {
            selected.push(exe.to_owned());
        }
    }
}

/// 历史配置可能保留大小写。常用 ASCII 进程名比较无需逐帧分配字符串。
pub fn matches(saved: &str, normalized: &str) -> bool {
    saved.eq_ignore_ascii_case(normalized)
        || (!saved.is_ascii() && saved.to_lowercase() == normalized)
}

/// 取消勾选时同时清除历史重复项，保持候选列表及滚动位置不变。
pub fn toggle(selected: &mut Vec<String>, name: &str) {
    let before = selected.len();
    selected.retain(|n| !matches(n, name));
    if selected.len() == before {
        selected.push(name.to_owned());
    }
}

/// 非预设项直接显示文件名。
pub fn label(exe: &str) -> &str {
    PRESETS.iter().find(|p| p.0 == exe).map_or(exe, |p| p.1)
}

/// 候选快照独立于勾选状态，连续切换不会导致行跳动。
pub fn choices(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut rows = default_apps();
    rows.extend(
        names
            .into_iter()
            .filter(|n| !n.is_empty())
            .map(|n| n.to_lowercase()),
    );
    rows.sort_by_cached_key(|n| (crate::pinyin::mixed_sort_key(label(n)), n.clone()));
    rows.dedup();
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_removes_legacy_duplicates_and_restores_only_selected_name() {
        let mut selected = vec!["ToDesk.EXE".into(), "todesk.exe".into()];
        toggle(&mut selected, "todesk.exe");
        assert!(selected.is_empty());
        toggle(&mut selected, "todesk.exe");
        assert_eq!(selected, ["todesk.exe"]);
    }

    #[test]
    fn candidates_merge_by_filename_and_sort_by_display_name() {
        let rows = choices(["ToDesk.EXE".into(), "微信.exe".into(), "Zoom.exe".into()]);
        assert_eq!(rows.len(), PRESETS.len() + 2);
        let pos = |name| rows.iter().position(|n| n == name).unwrap();
        assert!(pos("todesk.exe") < pos("微信.exe"));
        assert!(pos("微信.exe") < pos("zoom.exe"));
    }
}
