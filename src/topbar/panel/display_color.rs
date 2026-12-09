//! 亮度面板内按显示器展开的 DDC/CI 色彩控件。

use super::*;
use crate::topbar::brightness::color::{Action, Values};

// 色温、三路增益、页脚及底部留白使用固定行高，切换档位时控件位置保持稳定。
const EDITOR_HEIGHT: i32 = 160;
const MESSAGE_HEIGHT: i32 = 38;

#[derive(Default)]
pub(super) struct ColorEditor {
    values: Option<Values>,
    pending: Option<Action>,
    failed: bool,
    pub(super) revision: u64,
}

impl ColorEditor {
    fn available(&self) -> bool {
        self.values.as_ref().is_some_and(|values| {
            values.can_reset || values.preset.is_some() || values.gains.iter().any(Option::is_some)
        })
    }

    pub(super) fn height(&self) -> i32 {
        if self.available() {
            EDITOR_HEIGHT
        } else {
            MESSAGE_HEIGHT
        }
    }

    pub(super) fn update(&mut self, values: Values, ok: bool) -> bool {
        let height = self.height();
        self.values = Some(values);
        self.pending = None;
        self.failed = !ok;
        height != self.height()
    }
}

#[derive(Clone, Copy)]
pub(super) struct ColorPalette {
    pub(super) card_bg: Rgba,
    pub(super) hov_bg: Rgba,
    pub(super) press_bg: Rgba,
    pub(super) fg: Rgba,
    pub(super) fg_dim: Rgba,
}

impl StatusPanel {
    /// 折叠区重新打开时回读硬件，接收用户通过显示器按键修改的色彩。
    pub(super) fn activate_color(&mut self, index: usize, hit: PanelHit) {
        match hit {
            PanelHit::ColorToggle(_) => {
                if self.color_open == Some(index) {
                    self.color_open = None;
                } else {
                    self.color_open = Some(index);
                    self.queue_color(index, Action::Read);
                }
                self.resize_and_position();
            }
            PanelHit::ColorPreset(_, preset) => self.queue_color(index, Action::Preset(preset)),
            PanelHit::ColorReset(_) => self.queue_color(index, Action::Reset),
            _ => return,
        }
        self.render();
    }

    fn queue_color(&mut self, index: usize, action: Action) {
        self.bright_revision = self.bright_revision.wrapping_add(1);
        let revision = self.bright_revision;
        let job = brightness::ColorJob {
            index,
            revision,
            action,
        };
        let queued = self
            .bright_worker
            .color(self.bright_reply_window, self.bright_token, job);
        let editor = &mut self.bright_rows[index].color;
        if queued {
            editor.pending = Some(action);
            editor.revision = revision;
            if let Action::Gain(channel, value) = action {
                if let Some(gain) = editor
                    .values
                    .as_mut()
                    .and_then(|values| values.gains[channel].as_mut())
                {
                    gain.value = value;
                }
            }
        }
        editor.failed = !queued;
    }

    /// RGB 滑块直接显示硬件整数，异步回读确认结果。
    pub(super) fn apply_gain_slider(&mut self, index: usize, channel: usize, fraction: f32) {
        let editor = &self.bright_rows[index].color;
        let Some(gain) = editor
            .values
            .as_ref()
            .and_then(|values| values.gains[channel])
        else {
            return;
        };
        let value = (f64::from(fraction) * f64::from(gain.max)).round() as u32;
        if value != gain.value || editor.failed {
            self.queue_color(index, Action::Gain(channel, value));
        }
    }

    pub(super) fn draw_color_toggle(
        &mut self,
        sf: &mut Surface,
        area: RECT,
        index: usize,
        palette: ColorPalette,
    ) {
        let open = self.color_open == Some(index);
        let label = if open { "色彩 ▴" } else { "色彩 ▾" };
        self.draw_color_button(sf, area, label, PanelHit::ColorToggle(index), palette);
    }

    pub(super) fn draw_color_editor(
        &mut self,
        sf: &mut Surface,
        area: RECT,
        index: usize,
        palette: ColorPalette,
    ) {
        let d = self.dpi;
        let s = d as f32 / 96.0;
        let box_rect = RECT {
            bottom: area.bottom - dp(8, d),
            ..area
        };
        sf.fill_rrect(&box_rect, 8.0 * s, palette.card_bg);
        let content = RECT {
            left: area.left + dp(10, d),
            right: area.right - dp(10, d),
            ..box_rect
        };
        let editor = &self.bright_rows[index].color;
        if !editor.available() {
            let message = match (editor.pending, editor.failed) {
                (Some(Action::Read), _) => "正在读取色彩设置",
                (_, true) => "色彩设置读取失败",
                _ => "此显示器的 DDC/CI 色彩不可调",
            };
            draw_transparent_text_aligned(
                sf,
                &mut self.scratch,
                message,
                self.font_sub,
                &content,
                palette.fg_dim,
                TextAlign::Center,
                false,
                s,
            );
            return;
        }
        let Some(values) = editor.values.as_ref().cloned() else {
            return;
        };
        let ready = matches!(editor.pending, None | Some(Action::Gain(..)));
        let hint = if editor.failed {
            "调节未确认，可重试"
        } else if editor.pending == Some(Action::Reset) {
            "正在恢复调色前的设置"
        } else if editor.pending.is_some() && !ready {
            "正在读取色彩设置"
        } else if values.needs_user_preset() {
            "切到自定义档可调 RGB"
        } else {
            ""
        };

        let preset_row = RECT {
            bottom: content.top + dp(32, d),
            ..content
        };
        draw_transparent_text_aligned(
            sf,
            &mut self.scratch,
            "色温",
            self.font_sub,
            &preset_row,
            palette.fg_dim,
            TextAlign::Left,
            false,
            s,
        );
        let previous = RECT {
            left: content.left + dp(74, d),
            right: content.left + dp(102, d),
            ..preset_row
        };
        let next = RECT {
            left: content.right - dp(28, d),
            ..preset_row
        };
        let label_rect = RECT {
            left: previous.right,
            right: next.left,
            ..preset_row
        };
        let label = values.preset.map_or_else(|| "不可调".into(), preset_label);
        draw_transparent_text_aligned(
            sf,
            &mut self.scratch,
            &label,
            self.font,
            &label_rect,
            palette.fg,
            TextAlign::Center,
            false,
            s,
        );
        if ready
            && values.preset.is_some()
            && values
                .presets
                .iter()
                .any(|&mode| Some(mode) != values.preset)
        {
            let presets = &values.presets;
            let current = presets
                .iter()
                .position(|&preset| Some(preset) == values.preset);
            let prev_preset = current.map_or(presets.len() - 1, |i| {
                (i + presets.len() - 1) % presets.len()
            });
            let next_preset = current.map_or(0, |i| (i + 1) % presets.len());
            if presets.len() > 1 {
                self.draw_color_button(
                    sf,
                    previous,
                    "‹",
                    PanelHit::ColorPreset(index, presets[prev_preset]),
                    palette,
                );
            }
            self.draw_color_button(
                sf,
                next,
                "›",
                PanelHit::ColorPreset(index, presets[next_preset]),
                palette,
            );
        }

        // 轨道和数值都按每个通道的硬件范围绘制。
        for (channel, (label, accent)) in [("红", 0xe45959), ("绿", 0x38a470), ("蓝", 0x4a83e9)]
            .into_iter()
            .enumerate()
        {
            let top = preset_row.bottom + dp(30 * channel as i32, d);
            let row = RECT {
                top,
                bottom: preset_row.bottom + dp(30 * (channel as i32 + 1), d),
                ..content
            };
            let track = RECT {
                left: row.left + dp(24, d),
                right: row.right - dp(48, d),
                ..row
            };
            let hit = PanelHit::DisplaySlider(DisplaySlider::Gain { index, channel });
            let mut value = "不可调".to_string();
            if let Some(gain) = values.gains[channel] {
                let enabled = ready && !values.needs_user_preset();
                if enabled {
                    let hover = if self.pressed == hit {
                        Some(palette.press_bg)
                    } else if self.hover == hit {
                        Some(palette.hov_bg)
                    } else {
                        None
                    };
                    if let Some(hover) = hover {
                        sf.fill_rrect(&track, 6.0 * s, hover);
                    }
                    self.zones.push((track, hit));
                }
                let color = if enabled {
                    rgb(accent, 1.0)
                } else {
                    palette.fg_dim
                };
                self.draw_slider(
                    sf,
                    &track,
                    gain.value as f32 / gain.max as f32,
                    self.dark,
                    color,
                    s,
                );
                value = gain.value.to_string();
            }
            draw_transparent_text_aligned(
                sf,
                &mut self.scratch,
                label,
                self.font_sub,
                &row,
                palette.fg_dim,
                TextAlign::Left,
                false,
                s,
            );
            let value_rect = RECT {
                left: track.right,
                ..row
            };
            draw_transparent_text_aligned(
                sf,
                &mut self.scratch,
                &value,
                self.font_sub,
                &value_rect,
                palette.fg_dim,
                TextAlign::Right,
                false,
                s,
            );
        }

        let footer = RECT {
            top: preset_row.bottom + dp(90, d),
            ..content
        };
        let reset = RECT {
            left: footer.right - dp(52, d),
            ..footer
        };
        let hint_rect = RECT {
            right: reset.left,
            ..footer
        };
        draw_transparent_text_aligned(
            sf,
            &mut self.scratch,
            hint,
            self.font_sub,
            &hint_rect,
            palette.fg_dim,
            TextAlign::Left,
            false,
            s,
        );
        if ready && values.can_reset {
            self.draw_color_button(sf, reset, "重置", PanelHit::ColorReset(index), palette);
        } else {
            draw_transparent_text_aligned(
                sf,
                &mut self.scratch,
                "重置",
                self.font_sub,
                &reset,
                palette.fg_dim,
                TextAlign::Center,
                false,
                s,
            );
        }
    }

    fn draw_color_button(
        &mut self,
        sf: &mut Surface,
        area: RECT,
        label: &str,
        hit: PanelHit,
        palette: ColorPalette,
    ) {
        let scale = self.dpi as f32 / 96.0;
        if self.pressed == hit {
            sf.fill_rrect(&area, 6.0 * scale, palette.press_bg);
        } else if self.hover == hit {
            sf.fill_rrect(&area, 6.0 * scale, palette.hov_bg);
        }
        draw_transparent_text_aligned(
            sf,
            &mut self.scratch,
            label,
            self.font_sub,
            &area,
            palette.fg,
            TextAlign::Center,
            false,
            scale,
        );
        self.zones.push((area, hit));
    }
}

/// 使用 MCCS 的档位名，厂商自定义编码保留原值供识别。
fn preset_label(preset: u8) -> String {
    const KELVIN: [u16; 8] = [4000, 5000, 6500, 7500, 8200, 9300, 10000, 11500];
    match preset {
        0x01 => "sRGB".into(),
        0x02 => "原生".into(),
        0x03..=0x0a => format!("{} K", KELVIN[usize::from(preset - 0x03)]),
        0x0b => "自定义".into(),
        0x0c..=0x0d => format!("自定义 {}", preset - 0x0a),
        _ => format!("档位 0x{preset:02X}"),
    }
}
