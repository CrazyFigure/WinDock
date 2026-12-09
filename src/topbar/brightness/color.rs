//! 通过显示器的 DDC/CI 色彩寄存器读取、调节和恢复实际设置。

use windows::Win32::Devices::Display::{
    CapabilitiesRequestAndCapabilitiesReply, GetCapabilitiesStringLength,
    GetVCPFeatureAndVCPFeatureReply, SetVCPFeature,
};
use windows::Win32::Foundation::HANDLE;

use super::retry_ddc_read;

// MCCS 0x14 选择色温预设，0x16、0x18、0x1A 分别是红、绿、蓝增益。
const COLOR_PRESET: u8 = 0x14;
const GAINS: [u8; 3] = [0x16, 0x18, 0x1a];
const MAX_CAPABILITIES_LEN: u32 = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Read,
    Gain(usize, u32),
    Preset(u8),
    Reset,
}

#[derive(Clone, Copy)]
pub(crate) struct Gain {
    pub value: u32,
    pub max: u32,
}

#[derive(Clone, Default)]
pub(crate) struct Values {
    pub gains: [Option<Gain>; 3],
    pub preset: Option<u8>,
    pub presets: Vec<u8>,
    pub can_reset: bool,
}

impl Values {
    /// 显示器公开了自定义档时，在自定义档开放 RGB，避免改动固定色温档。
    pub fn needs_user_preset(&self) -> bool {
        self.preset.is_some_and(|preset| !is_user_preset(preset))
            && self.presets.iter().copied().any(is_user_preset)
    }
}

fn is_user_preset(code: u8) -> bool {
    matches!(code, 0x0b..=0x0d)
}

pub(crate) struct Original {
    preset: Option<u8>,
    // 固件可能按色温档保存 RGB，每个改过的档位分别保留原始增益。
    gains: Vec<(Option<u8>, [Option<u32>; 3])>,
}

impl Original {
    fn remember_gain(&mut self, preset: Option<u8>, channel: usize, value: u32) {
        let i = self
            .gains
            .iter()
            .position(|(mode, _)| *mode == preset)
            .unwrap_or_else(|| {
                self.gains.push((preset, [None; 3]));
                self.gains.len() - 1
            });
        self.gains[i].1[channel].get_or_insert(value);
    }

    /// 先恢复各档增益，再切回初始档位。部分失败时保留记录供重试。
    fn restore(&self, handle: HANDLE) -> bool {
        let mut ok = true;
        for (preset, gains) in &self.gains {
            if select_preset(handle, *preset) {
                for (code, value) in GAINS.into_iter().zip(gains) {
                    if let Some(value) = *value {
                        ok &= get_vcp(handle, code).is_some_and(|(current, max)| {
                            current == value || (value <= max && write_vcp(handle, code, value))
                        });
                    }
                }
            } else {
                ok = false;
            }
        }
        select_preset(handle, self.preset) && ok
    }
}

/// 首次展开才读能力和色彩，后续动作回读固件提供的实际值。
pub(super) fn apply(
    handle: HANDLE,
    values: &mut Values,
    original: &mut Option<Original>,
    action: Action,
) -> bool {
    let ok = match action {
        Action::Read => {
            values.presets = supported_presets(handle);
            true
        }
        Action::Gain(channel, value) => set_gain(handle, values, original, channel, value),
        Action::Preset(preset) => read_preset(handle).is_some_and(|current| {
            if !values.presets.contains(&preset) {
                return false;
            }
            if current == preset {
                return true;
            }
            original.get_or_insert(Original {
                preset: Some(current),
                gains: Vec::new(),
            });
            write_vcp(handle, COLOR_PRESET, u32::from(preset))
        }),
        Action::Reset => {
            let ok = original
                .as_ref()
                .is_some_and(|original| original.restore(handle));
            if ok {
                *original = None;
            }
            ok
        }
    };
    values.preset = read_preset(handle);
    values.gains = GAINS.map(|code| {
        let (value, max) = get_vcp(handle, code)?;
        (max > 0 && value <= max).then_some(Gain { value, max })
    });
    values.can_reset = original.is_some();
    ok
}

fn set_gain(
    handle: HANDLE,
    values: &Values,
    original: &mut Option<Original>,
    channel: usize,
    value: u32,
) -> bool {
    let Some(&code) = GAINS.get(channel) else {
        return false;
    };
    // 写入前核对当前值，避免把显示器按键刚切换的档位和增益记为错误基准。
    let preset = read_preset(handle);
    if values.preset != preset || values.needs_user_preset() {
        return false;
    }
    let Some((current, max)) = get_vcp(handle, code) else {
        return false;
    };
    if max == 0 || value > max || current > max {
        return false;
    }
    if current == value {
        return true;
    }
    original
        .get_or_insert(Original {
            preset,
            gains: Vec::new(),
        })
        .remember_gain(preset, channel, current);
    write_vcp(handle, code, value)
}

fn select_preset(handle: HANDLE, target: Option<u8>) -> bool {
    let Some(target) = target else { return true };
    let Some(current) = read_preset(handle) else {
        return false;
    };
    current == target || write_vcp(handle, COLOR_PRESET, u32::from(target))
}

fn read_preset(handle: HANDLE) -> Option<u8> {
    // 非连续 VCP 的档位在当前值低字节，上半部分由 MCCS 版本和固件定义。
    get_vcp(handle, COLOR_PRESET).map(|(value, _)| value as u8)
}

fn get_vcp(handle: HANDLE, code: u8) -> Option<(u32, u32)> {
    retry_ddc_read(|| {
        let (mut value, mut max) = (0, 0);
        (unsafe { GetVCPFeatureAndVCPFeatureReply(handle, code, None, &mut value, Some(&mut max)) }
            != 0)
            .then_some((value, max))
    })
}

/// 必须确认回读，部分固件会接受写指令但忽略当前模式不可调的值。
fn write_vcp(handle: HANDLE, code: u8, value: u32) -> bool {
    if unsafe { SetVCPFeature(handle, code, value) } == 0 {
        return false;
    }
    for attempt in 0..2 {
        let actual = if code == COLOR_PRESET {
            read_preset(handle).map(u32::from)
        } else {
            get_vcp(handle, code).map(|(value, _)| value)
        };
        if actual == Some(value) {
            return true;
        }
        if attempt == 0 {
            std::thread::sleep(std::time::Duration::from_millis(75));
        }
    }
    false
}

fn supported_presets(handle: HANDLE) -> Vec<u8> {
    let mut len = 0;
    if unsafe { GetCapabilitiesStringLength(handle, &mut len) } == 0
        || !(1..=MAX_CAPABILITIES_LEN).contains(&len)
    {
        return Vec::new();
    }
    let mut raw = vec![0; len as usize];
    if unsafe { CapabilitiesRequestAndCapabilitiesReply(handle, &mut raw) } == 0 {
        return Vec::new();
    }
    parse_presets(&String::from_utf8_lossy(&raw))
}

/// 只解析 vcp 下 0x14 的取值，跳过其他功能的列表和厂商扩展码。
fn parse_presets(source: &str) -> Vec<u8> {
    let Some((_, mut rest)) = source.split_once("vcp(") else {
        return Vec::new();
    };
    while !rest.is_empty() {
        rest = rest.trim_start();
        let end = rest
            .find(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '(' | ')'))
            .unwrap_or(rest.len());
        if end == 0 {
            break;
        }
        let (code, tail) = rest.split_at(end);
        rest = tail.trim_start();
        if let Some(list) = rest.strip_prefix('(') {
            let Some((values, tail)) = list.split_once(')') else {
                break;
            };
            if code == "14" {
                let mut presets: Vec<_> = values
                    .split_ascii_whitespace()
                    .filter_map(|value| u8::from_str_radix(value, 16).ok())
                    .filter(|&value| value != 0)
                    .collect();
                presets.sort_unstable();
                presets.dedup();
                return presets;
            }
            rest = tail;
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_use_only_values_advertised_for_color() {
        assert_eq!(
            parse_presets("(vcp(60(14 05) 16 14 (08 05 06 0B 05 00 bad) E2A020(00 02)))"),
            [5, 6, 8, 11],
        );
        assert!(parse_presets("(vcp(16 14 60(0F 11))foo(14(05)))").is_empty());
    }

    #[test]
    fn reset_remembers_first_gain_for_each_preset() {
        let mut original = Original {
            preset: Some(5),
            gains: Vec::new(),
        };
        original.remember_gain(Some(11), 0, 50);
        original.remember_gain(Some(11), 0, 42);
        original.remember_gain(Some(11), 2, 40);
        original.remember_gain(Some(12), 0, 65);
        assert_eq!(
            original.gains,
            [
                (Some(11), [Some(50), None, Some(40)]),
                (Some(12), [Some(65), None, None]),
            ]
        );
    }
}
