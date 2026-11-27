//! 整帧渲染器（Python `ui.py` `_draw_*` 全系的逐行移植，纯软件渲染）。
//!
//! 画布跨帧复用（Python 版同样不每帧清屏：主页面整屏铺摄像头或底色、
//! 设置页整屏底色）。文本不再走 Python 的「芯片缓存」（draw_string 光栅化
//! 每帧 ~35ms 才需要的优化）——Rust 光栅化单字形后缓存，blit 亚毫秒。

use std::time::Instant;

use o5_perf::{Metric, PerfSnapshot, TimingSnapshot};

use crate::image::{ClipRect, Color, Image};
use crate::layout::*;
use crate::state::{state_label, KnowledgeCard, TranscriptKind, UiView};
use crate::text::{display_units, fit_units, wrap_text};
use crate::font::FontSet;

/// 设备标识（点徽章弹信息卡）：wlan MAC + 主机名（设备侧读，无需配置）。
#[derive(Clone, Debug, Default)]
pub struct DeviceInfo {
    pub mac: String,
    pub host: String,
}

/// 读设备标识（文件不存在/PC 上为空串，不报错）。
pub fn read_device_info() -> DeviceInfo {
    DeviceInfo {
        mac: std::fs::read_to_string("/sys/class/net/wlan0/address")
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
        host: std::fs::read_to_string("/etc/hostname")
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
    }
}

/// 触摸按压目标（沿检测期间的高亮状态 + 释放判定）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TouchTarget {
    /// 主界面第 n 个按钮。
    Btn(usize),
    MenuBack,
    MenuMinus,
    MenuBar,
    MenuPlus,
    MenuOmnicam,
    MenuPerf,
    MenuAsr,
    Quit,
    Status,
    DevInfo,
}

/// 交互态（触摸按压高亮 + 设置页开关 + 信息卡计时）。
#[derive(Default)]
pub struct Interaction {
    /// 二级菜单（设置页）打开时主界面不响应触摸。
    pub menu_open: bool,
    pub press_target: Option<TouchTarget>,
    /// 设备信息卡显示截止时刻。
    pub info_until: Option<Instant>,
}

/// 折行（`wrap_text`）后避头：行首若是收尾标点，挪回上一行末尾
/// （允许上一行超出一个标点宽度），避免「。」「！」单独起一行。
fn wrap_cjk(text: &str, max_units: f64) -> Vec<String> {
    const NO_HEAD: &str = "，。！？、；：」』）》〉…,.!?;:)";
    let mut out: Vec<String> = Vec::new();
    for line in wrap_text(text, max_units) {
        let mut rest = line.as_str();
        if let Some(prev) = out.last_mut() {
            while let Some(ch) = rest.chars().next().filter(|c| NO_HEAD.contains(*c)) {
                prev.push(ch);
                rest = &rest[ch.len_utf8()..];
            }
            if rest.is_empty() && !line.is_empty() {
                continue;
            }
        }
        out.push(rest.to_string());
    }
    // 孤字：末行只剩一个字（可带标点）时，从上一行借一个字下来
    let n = out.len();
    if n >= 2 {
        let solo = out[n - 1].chars().filter(|c| !NO_HEAD.contains(*c)).count() <= 1;
        let prev_len = out[n - 2].chars().count();
        if solo && prev_len > 4 {
            let mut prev: Vec<char> = out[n - 2].chars().collect();
            let mut k = prev.len() - 1;
            // 不把标点借下去（会变成行首标点）
            while k > 0 && NO_HEAD.contains(prev[k]) {
                k -= 1;
            }
            let moved: String = prev.drain(k..).collect();
            out[n - 2] = prev.into_iter().collect();
            out[n - 1] = moved + &out[n - 1];
        }
    }
    out
}

/// 整帧渲染器。
pub struct Renderer {
    pub canvas: Image,
    pub fonts: FontSet,
    pub screen_w: i32,
    pub screen_h: i32,
    buttons: Vec<Button>,
    pub device: DeviceInfo,
    /// 动画相位基准（等待点点跳动）。
    epoch: Instant,
}

impl Renderer {
    pub fn new(screen_w: i32, screen_h: i32, fonts: FontSet, device: DeviceInfo) -> Renderer {
        Renderer {
            canvas: Image::new(screen_w as u32, screen_h as u32),
            fonts,
            screen_w,
            screen_h,
            buttons: buttons(screen_w).to_vec(),
            device,
            epoch: Instant::now(),
        }
    }

    // ------------------------------------------------------------------
    // 文本（`_blit_text` 的直接绘制版）
    // ------------------------------------------------------------------

    /// 画文本：`bg=Some` 时先铺实底芯片矩形（按钮/设置页等不透光控件），
    /// `bg=None` 为透明底文字（掩膜透明写，底透出被压暗的摄像头画面）。
    /// 芯片矩形尺寸 = Python 版的 est_w（显示宽度估算 + 12）× (字号 + 8)，
    /// 字形超出芯片部分丢弃（对齐 Python 芯片/掩膜裁剪语义）。
    fn blit_text(&mut self, x: i32, y: i32, text: &str, fg: Color, size: u16, bg: Option<Color>) {
        let est_w = (display_units(text) * size as f64) as i32 + 12;
        let w = est_w.min(self.screen_w - x);
        let hh = (size as i32 + 8).min(self.screen_h - y);
        if w <= 0 || hh <= 0 {
            return;
        }
        if let Some(bg) = bg {
            self.canvas.fill_rect(x, y, w, hh, bg);
        }
        let clip = ClipRect::new(x, y, w, hh);
        self.fonts
            .draw_string(&mut self.canvas, x + 6, y + 4, text, fg, size, Some(clip));
    }

    // ------------------------------------------------------------------
    // 拍学机文本工具（按真实字形前进量测宽、按视觉中线摆放，不再用芯片裁剪）
    // ------------------------------------------------------------------

    /// 文本实际像素宽度（字形前进量之和；字形已缓存，开销可忽略）。
    fn text_w(&mut self, text: &str, size: u16) -> i32 {
        text.chars()
            .map(|ch| self.fonts.glyph(size, ch).advance)
            .sum::<f32>()
            .round() as i32
    }

    /// 左对齐画一行字，`cy` 为这行字的视觉中线（CJK 字面中心约在基线上方 0.38em）。
    fn text_mid(&mut self, x: i32, cy: i32, text: &str, fg: Color, size: u16) {
        let baseline = cy as f32 + size as f32 * 0.36;
        let top = (baseline - self.fonts.ascent(size)).round() as i32;
        self.fonts.draw_string(&mut self.canvas, x, top, text, fg, size, None);
    }

    /// 以 (cx, cy) 为中心画一行字。
    fn text_center(&mut self, cx: i32, cy: i32, text: &str, fg: Color, size: u16) {
        let w = self.text_w(text, size);
        self.text_mid(cx - w / 2, cy, text, fg, size);
    }

    // ------------------------------------------------------------------
    // 主页面
    // ------------------------------------------------------------------

    pub fn draw_main(&mut self, view: &UiView, inter: &Interaction, snap: &TimingSnapshot, perf: &PerfSnapshot) {
        let now = Instant::now();
        // 背景：定格画面 > 实时取景 > 底色
        let full = |img: &Option<std::sync::Arc<Image>>| {
            img.as_ref()
                .filter(|c| c.width as i32 == self.screen_w && c.height as i32 == self.screen_h)
                .cloned()
        };
        match full(&view.frozen).or_else(|| full(&view.cam_preview)) {
            Some(bg) => self.canvas.draw_image(0, 0, &bg),
            None => self.canvas.fill_rect(0, 0, self.screen_w, self.screen_h, COLOR_BG),
        }
        let since_freeze = view
            .frozen
            .as_ref()
            .and(view.frozen_at)
            .map(|t| now.saturating_duration_since(t).as_secs_f32());

        // 快门闪白：定格后 0.28s 内从白渐隐，告诉孩子「拍到了」
        if let Some(t) = since_freeze.filter(|t| *t < PX_FLASH_S) {
            let a = ((1.0 - t / PX_FLASH_S) * 210.0) as u8;
            self.canvas
                .fill_round_rect(0, 0, self.screen_w, self.screen_h, 0, PX_WHITE, a);
        }

        self.draw_topbar(view, inter);

        if let Some((text, until)) = &view.tool_chip {
            if now < *until {
                let text = text.clone();
                self.draw_tool_chip(&text, now);
            }
        }
        if view.perf_panel {
            self.draw_perf_panel(view, snap, perf);
        } else if let Some(card) = &view.card {
            self.draw_knowledge_card(card);
        } else if let Some(t) = since_freeze.filter(|t| *t < PX_LOOKING_MAX_S) {
            // 定格后、模型出卡片前的 1~3 秒：占位卡「小松果老师在看…」
            self.draw_looking_card(t);
        }
        self.draw_transcript(SUBTITLE_TOP, SUBTITLE_BOTTOM, view);
        self.draw_buttons(view, inter);
    }

    /// 顶栏：暖深棕半透明条 + 圆形 logo + 标题/提示 + 状态胶囊 + 退出。
    fn draw_topbar(&mut self, view: &UiView, inter: &Interaction) {
        self.canvas
            .fill_round_rect(0, 0, self.screen_w, TOPBAR_H, 0, PX_WARM_DARK, 190);
        self.canvas.fill_circle(28, 26, 18, PAXUEJI_ORANGE, 255);
        self.text_center(28, 26, "拍", PX_WHITE, 20);
        self.text_mid(54, 16, "拍学机", PX_CREAM, 20);
        let hint = if view.think_active {
            "小松果老师在想…"
        } else if view.frozen.is_some() {
            "可以随时问我问题哦"
        } else {
            "对准想认识的东西，问我「这是什么」"
        };
        self.text_mid(54, 38, hint, PX_CREAM_DIM, 16);
        self.draw_dev_badge(view, inter);

        // 状态胶囊（命中区不变：status_chip_x..+104, y 8..44）
        let sx = status_chip_x(self.screen_w);
        let pressed = inter.press_target == Some(TouchTarget::Status);
        let (label, _) = state_label(view.session_state);
        let (dot, bg, fg) = match view.session_state {
            crate::state::SessionPhase::Ready => (Some(PX_GREEN), PX_CREAM, PX_BROWN),
            crate::state::SessionPhase::Failed | crate::state::SessionPhase::Closed => {
                (None, PX_RED, PX_WHITE)
            }
            crate::state::SessionPhase::Idle => (Some(PX_BROWN_SOFT), PX_CREAM, PX_BROWN),
            _ => (Some(PX_AMBER), PX_CREAM, PX_BROWN),
        };
        let bg = if pressed { bg.brighten(30) } else { bg };
        self.canvas.fill_round_rect(sx, 10, 104, 32, 16, bg, 255);
        match dot {
            Some(dc) => {
                self.canvas.fill_circle(sx + 20, 26, 6, dc, 255);
                let tw = self.text_w(label, 17);
                self.text_mid(sx + 32 + (64 - tw) / 2, 26, label, fg, 17);
            }
            None => self.text_center(sx + 52, 26, label, fg, 17),
        }

        // 退出（命中区 w-70..w-8）
        let qx = self.screen_w - 70;
        let q_op = if inter.press_target == Some(TouchTarget::Quit) { 120 } else { 60 };
        self.canvas.fill_round_rect(qx, 10, 62, 32, 16, PX_WHITE, q_op);
        self.text_center(qx + 31, 26, "退出", PX_CREAM, 17);
    }

    /// 底部三个按钮：更多 / 快门 / 静音（几何与命中区不变，只换画法）。
    fn draw_buttons(&mut self, view: &UiView, inter: &Interaction) {
        let labels = self.button_labels(view);
        let buttons: Vec<Button> = self.buttons.to_vec();
        for (i, b) in buttons.iter().enumerate() {
            let pressed = inter.press_target == Some(TouchTarget::Btn(i));
            let (x, y, w, h) = (b.x, b.y + 4, b.w, b.h - 8);
            let (cx, cy) = (x + w / 2, y + h / 2);
            match b.action {
                ButtonAction::Shutter => {
                    let frozen = view.frozen.is_some();
                    let (bg, fg) = if frozen {
                        (PX_CREAM, PX_ORANGE_DEEP)
                    } else {
                        (PAXUEJI_ORANGE, PX_WHITE)
                    };
                    let bg = if pressed { bg.brighten(30) } else { bg };
                    // 软阴影 + 胶囊 + 白描边
                    self.canvas
                        .fill_round_rect(x + 2, y + 4, w, h, h / 2, Color(0, 0, 0), 60);
                    self.canvas.fill_round_rect(x, y, w, h, h / 2, bg, 255);
                    self.canvas.stroke_round_rect(x, y, w, h, h / 2, 3, PX_WHITE);
                    // 快门图标：圆环 + 实心点
                    let size = if frozen { 26 } else { SHUTTER_FONT };
                    let tw = self.text_w(labels[i], size);
                    let icon_r = 15;
                    let total = icon_r * 2 + 12 + tw;
                    let ix = cx - total / 2 + icon_r;
                    self.canvas.stroke_circle(ix, cy, icon_r, 3, fg);
                    self.canvas.fill_circle(ix, cy, 7, fg, 255);
                    self.text_mid(ix + icon_r + 12, cy, labels[i], fg, size);
                }
                ButtonAction::Mute if view.muted => {
                    let bg = if pressed { PX_CREAM.brighten(20) } else { PX_CREAM };
                    self.canvas.fill_round_rect(x, y, w, h, PX_R_BTN, bg, 255);
                    self.canvas
                        .stroke_round_rect(x, y, w, h, PX_R_BTN, 2, PAXUEJI_ORANGE);
                    self.text_center(cx, cy, labels[i], PX_ORANGE_DEEP, 24);
                }
                _ => {
                    let op = if pressed { 240 } else { 200 };
                    self.canvas.fill_round_rect(x, y, w, h, PX_R_BTN, PX_WARM_DARK, op);
                    self.canvas
                        .stroke_round_rect(x, y, w, h, PX_R_BTN, 2, PX_CREAM_DIM);
                    self.text_center(cx, cy, labels[i], PX_CREAM, 24);
                }
            }
        }
    }

    /// 查询状态胶囊（顶栏下方靠左，避开右侧知识卡片）：
    /// 「正在…」配跳动的三个点，「查到了」配绿点，其他提示配琥珀点。
    fn draw_tool_chip(&mut self, text: &str, now: Instant) {
        let size = 17;
        let tw = self.text_w(text, size);
        let (x, y, h) = (12, TOPBAR_H + 8, 34);
        let busy = text.starts_with("正在");
        let icon_w = if busy { 42 } else { 20 };
        let w = 14 + icon_w + tw + 16;
        self.canvas
            .fill_round_rect(x + 1, y + 3, w, h, h / 2, Color(0, 0, 0), 50);
        self.canvas.fill_round_rect(x, y, w, h, h / 2, PX_CREAM, 245);
        let cy = y + h / 2;
        if busy {
            let phase = now.saturating_duration_since(self.epoch).as_millis() / 220;
            for k in 0..3 {
                let lit = (phase % 3) as i32 == k;
                let r = if lit { 5 } else { 4 };
                let op = if lit { 255 } else { 110 };
                self.canvas
                    .fill_circle(x + 18 + k * 11, cy, r, PAXUEJI_ORANGE, op);
            }
        } else {
            let dot = if text.starts_with("查到") { PX_GREEN } else { PX_AMBER };
            self.canvas.fill_circle(x + 20, cy, 6, dot, 255);
        }
        self.text_mid(x + 14 + icon_w, cy, text, PX_BROWN, size);
    }

    /// 卡片外框：软阴影 + 奶油圆角底 + 橙色标题条（标题条高 `head_h`）。
    fn draw_card_frame(&mut self, x: i32, y: i32, w: i32, h: i32, head_h: i32) {
        let r = PX_R_CARD;
        self.canvas
            .fill_round_rect(x + 3, y + 5, w, h, r, Color(0, 0, 0), 70);
        self.canvas.fill_round_rect(x, y, w, h, r, PX_CREAM, 255);
        self.canvas
            .fill_round_rect(x, y, w, head_h + r, r, PAXUEJI_ORANGE, 255);
        self.canvas.fill_rect(x, y + head_h, w, r, PX_CREAM);
    }

    /// 知识卡片（右侧）：橙色标题条 + 圆点要点 + 来源，高度随内容、不越过字幕区。
    pub fn draw_knowledge_card(&mut self, card: &KnowledgeCard) {
        let (x, y, w) = CARD_RECT;
        let max_bottom = SUBTITLE_TOP - 10;
        let pad = 16;
        let inner = w - 2 * pad;
        let title_size: u16 = 24;
        let point_size: u16 = 19;
        let title_lines: Vec<String> =
            wrap_cjk(&card.title, inner as f64 / title_size as f64).into_iter().take(2).collect();
        let head_h = 14 + title_lines.len() as i32 * 32;

        // 要点行：(文本, 是否该要点首行)
        let mut rows: Vec<(String, bool)> = Vec::new();
        for p in card.points.iter().take(4) {
            for (i, l) in wrap_cjk(p, (inner - 18) as f64 / point_size as f64)
                .into_iter()
                .enumerate()
            {
                rows.push((l, i == 0));
            }
        }
        let row_h = 30;
        let src = card
            .source
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| fit_units(&format!("来源 · {s}"), inner as f64 / 16.0));
        let src_h = if src.is_some() { 26 } else { 0 };
        let room = max_bottom - y - head_h - 12 - src_h - 8;
        let fit = ((room / row_h).max(0) as usize).min(rows.len());
        let h = head_h + 12 + fit as i32 * row_h + src_h + 8;

        self.draw_card_frame(x, y, w, h, head_h);
        let mut ty = y + 7 + 16;
        for l in &title_lines {
            self.text_mid(x + pad, ty, l, PX_WHITE, title_size);
            ty += 32;
        }
        let mut ry = y + head_h + 12 + row_h / 2;
        for (text, first) in rows.into_iter().take(fit) {
            if first {
                self.canvas.fill_circle(x + pad + 5, ry, 4, PAXUEJI_ORANGE, 255);
            }
            self.text_mid(x + pad + 18, ry, &text, PX_BROWN, point_size);
            ry += row_h;
        }
        if let Some(s) = src {
            self.text_mid(x + pad, y + h - 8 - src_h / 2, &s, PX_BROWN_SOFT, 16);
        }
    }

    /// 「在看」占位卡：定格后模型还没出卡片时顶上，标题后三个点跳动，
    /// 下面几条奶油色骨架条呼吸，让 1~3 秒的等待看得见。
    fn draw_looking_card(&mut self, t: f32) {
        let (x, y, w) = CARD_RECT;
        let head_h = 46;
        let h = head_h + 12 + 3 * 30 + 14;
        self.draw_card_frame(x, y, w, h, head_h);
        let title = "小松果老师在看";
        self.text_mid(x + 16, y + head_h / 2, title, PX_WHITE, 22);
        let tw = self.text_w(title, 22);
        let phase = (t / 0.25) as i32;
        for k in 0..3 {
            let lit = phase % 3 == k;
            let op = if lit { 255 } else { 120 };
            self.canvas
                .fill_circle(x + 16 + tw + 10 + k * 10, y + head_h / 2 + 4, 3, PX_WHITE, op);
        }
        // 骨架条：透明度随时间呼吸
        let breathe = ((t * 3.0).sin() * 0.5 + 0.5) * 0.6 + 0.4;
        let op = (breathe * 255.0) as u8;
        let mut by = y + head_h + 14;
        for (k, frac) in [0.78f32, 0.62, 0.70].into_iter().enumerate() {
            let bw = ((w - 32 - 18) as f32 * frac) as i32;
            self.canvas
                .fill_circle(x + 21, by + 8, 4, PAXUEJI_ORANGE, if k == 0 { op } else { op / 2 + 40 });
            self.canvas
                .fill_round_rect(x + 34, by + 1, bw, 14, 7, PX_CREAM_DIM, op);
            by += 30;
        }
    }

    /// 字幕区：圆角暖色半透明底板，老师说的话用奶油白、小朋友说的话用暖黄，
    /// 标点不单独落到行首；只保留最近几行。
    fn draw_transcript(&mut self, top: i32, bottom: i32, view: &UiView) {
        let side = 10;
        let pad_x = 14;
        let avail_w = self.screen_w - 2 * side - 2 * pad_x;
        let size = FONT_BODY;
        let max_units = avail_w as f64 / size as f64;
        let line_h = size as i32 + 8;
        let max_lines = ((bottom - top - 10) / line_h).max(1);

        let entries: Vec<&crate::state::TranscriptEntry> =
            view.transcript.iter().rev().take(60).rev().collect();
        let mut lines: Vec<(String, TranscriptKind)> = Vec::new();
        for e in &entries {
            for l in wrap_cjk(&e.text, max_units) {
                lines.push((l, e.kind));
            }
        }
        let shown = &lines[lines.len().saturating_sub(max_lines as usize)..];
        if shown.is_empty() {
            return;
        }
        let panel_h = shown.len() as i32 * line_h + 10;
        let py = bottom - panel_h;
        self.canvas.fill_round_rect(
            side,
            py,
            self.screen_w - 2 * side,
            panel_h,
            14,
            PX_WARM_DARK,
            200,
        );
        let mut cy = py + 5 + line_h / 2;
        for (text, kind) in shown {
            let color = match kind {
                TranscriptKind::User => PX_SUB_USER,
                TranscriptKind::Model => PX_SUB_MODEL,
                _ => PX_SUB_SYS,
            };
            self.text_mid(side + pad_x, cy, text, color, size);
            cy += line_h;
        }
    }

    fn button_labels(&self, view: &UiView) -> [&'static str; 3] {
        let shutter = if view.frozen.is_some() { "再拍一张" } else { "拍" };
        let mute = if view.muted { "已静音" } else { "静音" };
        ["更多", shutter, mute]
    }

    // ------------------------------------------------------------------
    // 网络/性能面板（右上角，`_draw_perf_panel`）
    // ------------------------------------------------------------------

    fn draw_perf_panel(&mut self, view: &UiView, snap: &TimingSnapshot, perf: &PerfSnapshot) {
        self.canvas
            .blend_strip(PANEL.0, PANEL.1, PANEL.2, PANEL.3, COLOR_STRIP);
        self.canvas
            .draw_rect(PANEL.0, PANEL.1, PANEL.2, PANEL.3, COLOR_PANEL, 1);

        // (文本, 是否超标)：last(均avg) 取整 + ' ms'；超阈值标红
        let val = |m: &Option<Metric>, key: &str| -> (String, bool) {
            match m {
                None => ("-".to_string(), false),
                Some(m) => {
                    let txt = format!("{:.0}(均{:.0}) ms", m.last_ms, m.avg_ms);
                    let th = panel_threshold(key);
                    (txt, m.last_ms > th || m.avg_ms > th)
                }
            }
        };
        let net = val(&snap.net_rtt, "net_rtt");
        let ack = val(&snap.ack_rtt, "ack_rtt");
        let cts = val(&snap.capture_to_send, "capture_to_send");
        let resp = val(&snap.response, "response");
        let rtp = val(&snap.recv_to_play, "recv_to_play");
        let setup = snap.session_setup_s.filter(|&s| s != 0.0);
        let setup_txt = setup.map(|s| format!("{}s", s)).unwrap_or_else(|| "-".into());
        let setup_bad = setup.map(|s| s > 10.0).unwrap_or(false);
        let drop = snap.units_dropped;
        let unit_txt = format!(
            "{}{}",
            snap.units_sent,
            if drop > 0 { format!(" 丢{}", drop) } else { String::new() }
        );
        let cpu_txt = match perf.cpu_pct {
            Some(cpu) => format!("{}% wifi {}", cpu, perf.wifi_dbm.as_deref().unwrap_or("None")),
            None => "-".to_string(),
        };
        let cpu_bad = perf.cpu_pct.map(|c| c > 80).unwrap_or(false);
        let rows: [(&str, String, bool); 10] = [
            ("网RTT", net.0, net.1),
            ("ACK", ack.0, ack.1),
            ("采发", cts.0, cts.1),
            ("响应", resp.0, resp.1),
            ("出声", rtp.0, rtp.1),
            ("建会话", setup_txt, setup_bad),
            ("单元", unit_txt, drop > 0),
            ("RMS", format!("{:.3} ({:.0}dB)", view.mic_rms, view.mic_level_db), view.mic_rms > 0.5),
            ("CPU", cpu_txt, cpu_bad),
            (
                "速率",
                format!("↑{} ↓{} KB/s", perf.tx_kbs, perf.rx_kbs),
                false,
            ),
        ];
        let mut y = PANEL.1 + 4;
        for (label, txt, bad) in rows {
            self.blit_text(PANEL.0 + 10, y, label, COLOR_WARN, FONT_BODY, None);
            self.blit_text(
                PANEL.0 + 78,
                y,
                &txt,
                if bad { COLOR_ERR } else { COLOR_TEXT },
                FONT_BODY,
                None,
            );
            y += 26;
        }
        // 底部行：后台状态（思考中也在这提示）
        let mut bg = if view.background_line.is_empty() {
            "后台: 未配置".to_string()
        } else {
            view.background_line.clone()
        };
        if view.think_active {
            bg += "  思考…";
        }
        self.blit_text(
            PANEL.0 + 10,
            y,
            &fit_units(&bg, 11.5),
            COLOR_DIM,
            FONT_BODY,
            None,
        );
    }

    // ------------------------------------------------------------------
    // 设置页 / 徽章 / 信息卡
    // ------------------------------------------------------------------

    /// 设置页（「更多」）：展示版只保留音量；上游的摄像头/性能面板/公网/ASR
    /// 调试开关不再显示，触摸也不再响应（见 `ui.rs` on_press）。
    pub fn draw_menu(&mut self, view: &UiView, inter: &Interaction) {
        let vol = view.volume as i32;
        self.canvas.fill_rect(0, 0, self.screen_w, self.screen_h, PX_CREAM);

        // 橙色顶栏 + 返回胶囊
        self.canvas
            .fill_rect(0, 0, self.screen_w, TOPBAR_H, PAXUEJI_ORANGE);
        let back_op = if inter.press_target == Some(TouchTarget::MenuBack) { 120 } else { 60 };
        let (bx, by, bw, bh) = MENU_BACK;
        self.canvas.fill_round_rect(bx, by, bw - 20, bh, bh / 2, PX_WHITE, back_op);
        self.text_center(bx + (bw - 20) / 2, by + bh / 2, "‹ 返回", PX_WHITE, 19);
        self.text_center(self.screen_w / 2, TOPBAR_H / 2, "设置", PX_WHITE, 24);
        self.draw_dev_badge(view, inter);

        // 音量卡片
        let (cx0, cy0, cw, ch) = (16, TOPBAR_H + 16, self.screen_w - 32, 196);
        self.canvas
            .fill_round_rect(cx0 + 2, cy0 + 4, cw, ch, PX_R_CARD, Color(0, 0, 0), 25);
        self.canvas.fill_round_rect(cx0, cy0, cw, ch, PX_R_CARD, PX_WHITE, 255);
        self.text_mid(cx0 + 20, cy0 + 28, "小松果老师的声音", PX_BROWN, 22);
        let pct = format!("{}%", vol);
        let pw = self.text_w(&pct, 22);
        self.text_mid(cx0 + cw - 20 - pw, cy0 + 28, &pct, PX_ORANGE_DEEP, 22);

        // − / + 圆按钮（命中区 MENU_MINUS / MENU_PLUS 不变）
        let bar_cy = MENU_BAR_Y + MENU_BAR_H / 2;
        for (zone, label, target) in [
            (MENU_MINUS, "−", TouchTarget::MenuMinus),
            (MENU_PLUS, "+", TouchTarget::MenuPlus),
        ] {
            let c = if inter.press_target == Some(target) {
                PX_ORANGE_DEEP
            } else {
                PAXUEJI_ORANGE
            };
            let zx = zone.0 + zone.2 / 2;
            self.canvas.fill_circle(zx, bar_cy, 28, c, 255);
            self.text_center(zx, bar_cy, label, PX_WHITE, 32);
        }
        // 音量条：奶油色轨道 + 橙色填充 + 白色圆手柄
        let dragging = inter.press_target == Some(TouchTarget::MenuBar);
        let (tx, tw) = (MENU_BAR_X + 6, MENU_BAR_W - 12);
        self.canvas
            .fill_round_rect(tx, bar_cy - 8, tw, 16, 8, PX_CREAM_DIM, 255);
        let fill = (tw as f64 * vol as f64 / 100.0) as i32;
        if fill > 0 {
            self.canvas
                .fill_round_rect(tx, bar_cy - 8, fill.max(16), 16, 8, PAXUEJI_ORANGE, 255);
        }
        let hx = tx + fill;
        let hr = if dragging { 17 } else { 15 };
        self.canvas
            .fill_circle(hx + 1, bar_cy + 2, hr, Color(0, 0, 0), 50);
        self.canvas.fill_circle(hx, bar_cy, hr, PX_WHITE, 255);
        self.canvas.stroke_circle(hx, bar_cy, hr, 3, PAXUEJI_ORANGE);
        self.text_center(
            self.screen_w / 2,
            cy0 + ch - 26,
            "点 − / + 或拖动圆点调节",
            PX_BROWN_SOFT,
            17,
        );

        // 底部说明
        self.text_center(
            self.screen_w / 2,
            self.screen_h - 70,
            "拍学机 · 小松果老师陪你认识世界",
            PX_BROWN_SOFT,
            19,
        );
        self.text_center(
            self.screen_w / 2,
            self.screen_h - 40,
            "MiniCPM-o 5 · 松果CAM",
            PX_BROWN_SOFT,
            16,
        );
    }

    /// 顶栏设备编号徽章（config 的 device.label；空则不画）：标题右侧小胶囊。
    fn draw_dev_badge(&mut self, view: &UiView, inter: &Interaction) {
        let label = view.device_label.clone();
        if label.is_empty() {
            return;
        }
        let dw = self.text_w(&label, 16) + 18;
        let d_bg = if inter.press_target == Some(TouchTarget::DevInfo) {
            PX_AMBER.brighten(40)
        } else {
            PX_AMBER
        };
        self.canvas.fill_round_rect(DEV_BADGE_X, 6, dw, 22, 11, d_bg, 255);
        self.text_mid(DEV_BADGE_X + 9, 17, &label, PX_BROWN, 16);
    }

    /// 设备信息卡（点徽章弹出）：编号 / wlan MAC / 主机名，5s 自动消失。
    pub fn draw_info_card(&mut self, view: &UiView) {
        let label = view.device_label.as_str();
        let title = if label.is_empty() {
            "设备（未编号）".to_string()
        } else {
            format!("设备 {}", label)
        };
        let mac = format!("MAC  {}", if self.device.mac.is_empty() { "?" } else { &self.device.mac });
        let host = format!("主机  {}", if self.device.host.is_empty() { "?" } else { &self.device.host });
        let (pw, ph) = (400, 150);
        let (px, py) = ((self.screen_w - pw) / 2, (self.screen_h - ph) / 2);
        self.draw_card_frame(px, py, pw, ph, 44);
        self.text_center(px + pw / 2, py + 22, &title, PX_WHITE, 22);
        self.text_center(px + pw / 2, py + 78, &mac, PX_BROWN, 18);
        self.text_center(px + pw / 2, py + 114, &host, PX_BROWN, 18);
    }

    /// 整帧入口（`_draw`）：主界面或设置页 + 信息卡覆盖层。
    pub fn draw_frame(
        &mut self,
        view: &UiView,
        inter: &Interaction,
        now: Instant,
        snap: &TimingSnapshot,
        perf: &PerfSnapshot,
    ) {
        if inter.menu_open {
            self.draw_menu(view, inter);
        } else {
            self.draw_main(view, inter, snap, perf);
        }
        if let Some(until) = inter.info_until {
            if now < until {
                self.draw_info_card(view);
            }
        }
    }

    /// 当前会话状态（供测试断言按钮文案/颜色）。
    pub fn buttons_geometry(&self) -> &[Button] {
        &self.buttons
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::font::FontSet;
    use crate::state::{KnowledgeCard, SharedUiState};

    fn renderer() -> Renderer {
        Renderer::new(SCREEN_W, SCREEN_H, FontSet::fallback(), DeviceInfo::default())
    }

    fn view() -> UiView {
        SharedUiState::new().snapshot()
    }

    fn empty_snap() -> (TimingSnapshot, PerfSnapshot) {
        // TimingSnapshot 未实现 Default（o5-perf 契约），手动置空
        (
            TimingSnapshot {
                units_sent: 0,
                units_dropped: 0,
                turns: 0,
                audio_chunks: 0,
                capture_to_send: None,
                ack_rtt: None,
                recv_to_play: None,
                net_rtt: None,
                response: None,
                session_setup_s: None,
            },
            PerfSnapshot::default(),
        )
    }

    /// `Image::blend_pixel` 的同款混色（测试算期望值用）。
    fn mix(bg: Color, fg: Color, a: u32) -> Color {
        let m = |b: u8, f: u8| ((b as u32 * (255 - a) + f as u32 * a + 127) / 255) as u8;
        Color(m(bg.0, fg.0), m(bg.1, fg.1), m(bg.2, fg.2))
    }

    /// 定格但已过了闪白和「在看」时长的视图（避免时间相关的覆盖层干扰取样）。
    fn settled(st: &SharedUiState) -> UiView {
        let mut v = st.snapshot();
        if v.frozen.is_some() {
            v.frozen_at = Some(Instant::now() - std::time::Duration::from_secs(30));
        }
        v
    }

    #[test]
    fn main_frame_topbar_blend_over_bg() {
        let mut r = renderer();
        let (snap, perf) = empty_snap();
        r.draw_main(&view(), &Interaction::default(), &snap, &perf);
        // 顶栏：bg 上叠暖深棕（不透明度 190）
        assert_eq!(r.canvas.pixel(300, 30).unwrap(), mix(COLOR_BG, PX_WARM_DARK, 190));
        // 没有字幕、卡片时取景区是纯 bg
        assert_eq!(r.canvas.pixel(300, 200).unwrap(), COLOR_BG);
        assert_eq!(r.canvas.pixel(300, 320).unwrap(), COLOR_BG);
    }

    #[test]
    fn main_frame_button_colors() {
        let mut r = renderer();
        let (snap, perf) = empty_snap();
        r.draw_main(&view(), &Interaction::default(), &snap, &perf);
        // 更多 / 静音：暖深棕半透明圆角底；快门：橙色胶囊（采样点避开文字、图标和描边）
        let side = mix(COLOR_BG, PX_WARM_DARK, 200);
        assert_eq!(r.canvas.pixel(74, 390).unwrap(), side);
        assert_eq!(r.canvas.pixel(566, 390).unwrap(), side);
        assert_eq!(r.canvas.pixel(320, 386).unwrap(), PAXUEJI_ORANGE);
        // 圆角：按钮外接矩形的左上角像素不被涂
        assert_eq!(r.canvas.pixel(14, 380).unwrap(), COLOR_BG);
    }

    #[test]
    fn frozen_frame_covers_live_preview() {
        let st = SharedUiState::new();
        let solid = |c: u8| {
            Image::from_rgb(640, 480, vec![c; 640 * 480 * 3]).unwrap()
        };
        st.set_cam_preview(Some(solid(10)));
        st.set_frozen(Some(std::sync::Arc::new(solid(200))));
        let mut r = renderer();
        let (snap, perf) = empty_snap();
        r.draw_main(&settled(&st), &Interaction::default(), &snap, &perf);
        assert_eq!(r.canvas.pixel(300, 200).unwrap(), Color(200, 200, 200));
        // 定格后快门变成奶油底「再拍一张」
        assert_eq!(r.canvas.pixel(320, 386).unwrap(), PX_CREAM);
        st.set_frozen(None);
        r.draw_main(&st.snapshot(), &Interaction::default(), &snap, &perf);
        assert_eq!(r.canvas.pixel(300, 200).unwrap(), Color(10, 10, 10));
    }

    #[test]
    fn shutter_flash_then_looking_card() {
        let st = SharedUiState::new();
        let solid = Image::from_rgb(640, 480, vec![100; 640 * 480 * 3]).unwrap();
        st.set_frozen(Some(std::sync::Arc::new(solid)));
        let mut r = renderer();
        let (snap, perf) = empty_snap();
        // 刚按下快门：整屏被闪白提亮
        r.draw_main(&st.snapshot(), &Interaction::default(), &snap, &perf);
        let p = r.canvas.pixel(300, 200).unwrap();
        assert!(p.0 > 150, "闪白应提亮画面: {p:?}");
        // 0.5s 后：闪白结束，右侧出现「在看」占位卡（橙色标题条）
        let mut v = st.snapshot();
        v.frozen_at = Some(Instant::now() - std::time::Duration::from_millis(500));
        r.draw_main(&v, &Interaction::default(), &snap, &perf);
        assert_eq!(r.canvas.pixel(300, 200).unwrap(), Color(100, 100, 100));
        let (x, y, w) = CARD_RECT;
        assert_eq!(r.canvas.pixel(x + w - 10, y + 12).unwrap(), PAXUEJI_ORANGE);
        // 超过最长等待：占位卡收起
        r.draw_main(&settled(&st), &Interaction::default(), &snap, &perf);
        assert_eq!(r.canvas.pixel(x + w - 10, y + 12).unwrap(), Color(100, 100, 100));
        // 真卡片到了：显示真卡片（标题条仍是橙色，内容区奶油色）
        st.set_card(Some(KnowledgeCard {
            title: "苹果".into(),
            points: vec!["红红的".into()],
            source: None,
        }));
        let mut v = st.snapshot();
        v.frozen_at = Some(Instant::now() - std::time::Duration::from_millis(500));
        r.draw_main(&v, &Interaction::default(), &snap, &perf);
        assert_eq!(r.canvas.pixel(x + w - 10, y + 12).unwrap(), PAXUEJI_ORANGE);
    }

    #[test]
    fn menu_page_volume_bar_fill() {
        let st = SharedUiState::new();
        st.set_volume(50);
        let mut r = renderer();
        let inter = Interaction {
            menu_open: true,
            ..Default::default()
        };
        r.draw_menu(&st.snapshot(), &inter);
        // 轨道 x 126..454、中线 y=175：vol=50 → 填充到 290
        assert_eq!(r.canvas.pixel(200, 175).unwrap(), PAXUEJI_ORANGE);
        assert_eq!(r.canvas.pixel(400, 175).unwrap(), PX_CREAM_DIM);
        // 白色圆手柄中心在 hx=290
        assert_eq!(r.canvas.pixel(290, 175).unwrap(), PX_WHITE);
        // vol=0 时无填充，手柄在轨道左端
        st.set_volume(0);
        r.draw_menu(&st.snapshot(), &inter);
        assert_eq!(r.canvas.pixel(200, 175).unwrap(), PX_CREAM_DIM);
        assert_eq!(r.canvas.pixel(126, 175).unwrap(), PX_WHITE);
    }

    #[test]
    fn menu_page_hides_debug_toggles() {
        let st = SharedUiState::new();
        let mut r = renderer();
        let inter = Interaction {
            menu_open: true,
            ..Default::default()
        };
        r.draw_menu(&st.snapshot(), &inter);
        // 原摄像头 / 性能面板 / ASR 开关位置现在都是奶油底
        for y in [300, 337, 456] {
            assert_eq!(r.canvas.pixel(30, y).unwrap(), PX_CREAM, "y={y}");
        }
        // 关掉摄像头也不会在设置页出现开关色块
        st.set_camera_on(false);
        r.draw_menu(&st.snapshot(), &inter);
        assert_eq!(r.canvas.pixel(30, 300).unwrap(), PX_CREAM);
    }

    #[test]
    fn transcript_strip_and_scrolling() {
        let st = SharedUiState::new();
        for i in 0..30 {
            st.add_sys(&format!("第 {} 句话内容", i));
        }
        let mut r = renderer();
        let (snap, perf) = empty_snap();
        r.draw_main(&st.snapshot(), &Interaction::default(), &snap, &perf);
        // 字幕只保留按钮区上方两行：(370-282-10)/28 = 2 行，底板 y 304..370
        assert_eq!(r.canvas.pixel(500, 340).unwrap(), mix(COLOR_BG, PX_WARM_DARK, 200));
        // 底板外（取景区）保持纯 bg，不被字幕挡住
        assert_eq!(r.canvas.pixel(300, 250).unwrap(), COLOR_BG);
        assert_eq!(r.canvas.pixel(300, 300).unwrap(), COLOR_BG);
    }

    #[test]
    fn wrap_cjk_keeps_punctuation_off_line_head() {
        // 4 格一行：「。」不能单独起行，挂回上一行末尾
        let lines = wrap_cjk("一二三四。五六七八九十", 4.0);
        assert_eq!(lines[0], "一二三四。");
        assert!(lines.iter().all(|l| !l.starts_with('。')));
        // 末行孤字：从上一行借一个字
        let lines = wrap_cjk("一二三四五六七八九", 8.0);
        assert_eq!(lines, vec!["一二三四五六七".to_string(), "八九".to_string()]);
        // 末行孤字带标点：借字时不把标点借下去
        let lines = wrap_cjk("一二三四五六七，八。", 8.0);
        assert_eq!(lines.last().unwrap(), "七，八。");
        assert!(lines.iter().all(|l| !l.starts_with('，')));
    }

    #[test]
    fn info_card_overlay() {
        let st = SharedUiState::new();
        st.set_device_label("03");
        let mut r = Renderer::new(
            SCREEN_W,
            SCREEN_H,
            FontSet::fallback(),
            DeviceInfo {
                mac: "aa:bb:cc:dd:ee:ff".into(),
                host: "maixcam".into(),
            },
        );
        let (snap, perf) = empty_snap();
        let inter = Interaction {
            info_until: Some(Instant::now() + std::time::Duration::from_secs(5)),
            ..Default::default()
        };
        r.draw_frame(&st.snapshot(), &inter, Instant::now(), &snap, &perf);
        // 信息卡 400x150 居中（x 120..520, y 165..315）：橙色标题条 + 奶油内容区
        assert_eq!(r.canvas.pixel(140, 190).unwrap(), PAXUEJI_ORANGE);
        assert_eq!(r.canvas.pixel(140, 230).unwrap(), PX_CREAM);
        // 过期不画：回到主页面底色
        let inter2 = Interaction {
            info_until: Some(Instant::now() - std::time::Duration::from_secs(1)),
            ..Default::default()
        };
        r.draw_frame(&st.snapshot(), &inter2, Instant::now(), &snap, &perf);
        assert_eq!(r.canvas.pixel(140, 230).unwrap(), COLOR_BG);
    }

    #[test]
    fn dev_badge_drawn_when_label_set() {
        let st = SharedUiState::new();
        st.set_device_label("03");
        let mut r = renderer();
        let (snap, perf) = empty_snap();
        r.draw_main(&st.snapshot(), &Interaction::default(), &snap, &perf);
        // 徽章：标题右侧 (168, 6) 起的琥珀色小胶囊
        assert_eq!(r.canvas.pixel(172, 17).unwrap(), PX_AMBER);
        st.set_device_label("");
        r.draw_main(&st.snapshot(), &Interaction::default(), &snap, &perf);
        assert_eq!(r.canvas.pixel(172, 17).unwrap(), mix(COLOR_BG, PX_WARM_DARK, 190));
    }

    #[test]
    fn cam_preview_fullscreen_blit() {
        let st = SharedUiState::new();
        let mut cam = Image::new(SCREEN_W as u32, SCREEN_H as u32);
        cam.fill(Color(1, 2, 3));
        st.set_cam_preview(Some(cam));
        let mut r = renderer();
        let (snap, perf) = empty_snap();
        r.draw_main(&st.snapshot(), &Interaction::default(), &snap, &perf);
        // 相机画面铺满正文区
        assert_eq!(r.canvas.pixel(300, 200).unwrap(), Color(1, 2, 3));
        // 顶栏半透明叠在相机画面上
        assert_eq!(r.canvas.pixel(300, 30).unwrap(), mix(Color(1, 2, 3), PX_WARM_DARK, 190));
        // 尺寸不符的预览忽略（回退纯色底）
        st.set_cam_preview(Some(Image::new(320, 240)));
        r.draw_main(&st.snapshot(), &Interaction::default(), &snap, &perf);
        assert_eq!(r.canvas.pixel(300, 200).unwrap(), COLOR_BG);
    }

    #[test]
    fn knowledge_card_drawn_and_cleared_on_unfreeze() {
        let st = SharedUiState::new();
        st.set_card(Some(KnowledgeCard {
            title: "银杏叶".into(),
            points: vec!["秋天会变金黄".into(), "像一把小扇子".into()],
            source: Some("baike.com".into()),
        }));
        let mut r = renderer();
        let (snap, perf) = empty_snap();
        r.draw_main(&st.snapshot(), &Interaction::default(), &snap, &perf);
        let (x, y, w) = CARD_RECT;
        // 橙色标题条（标题一行高 46）+ 奶油内容区
        assert_eq!(r.canvas.pixel(x + w - 10, y + 12).unwrap(), PAXUEJI_ORANGE);
        assert_eq!(r.canvas.pixel(x + w - 10, y + 66).unwrap(), PX_CREAM);
        // 外接矩形左上角是圆角外，不被涂
        assert_eq!(r.canvas.pixel(x, y).unwrap(), COLOR_BG);
        st.set_frozen(None);
        r.draw_main(&st.snapshot(), &Interaction::default(), &snap, &perf);
        assert_eq!(r.canvas.pixel(x + w - 10, y + 66).unwrap(), COLOR_BG);
    }

    #[test]
    fn perf_panel_replaces_metrics() {
        let st = SharedUiState::new();
        st.toggle_perf_panel();
        let mut r = renderer();
        let (mut snap, _perf) = empty_snap();
        snap.units_sent = 42;
        snap.units_dropped = 1;
        let perf = PerfSnapshot {
            cpu_pct: Some(50),
            wifi_dbm: Some("-55".into()),
            tx_kbs: 12,
            rx_kbs: 34,
            ui_fps: 15.0,
        };
        let v = st.snapshot();
        r.draw_main(&v, &Interaction::default(), &snap, &perf);
        // 面板底色：bg 混 strip(12,12,16)
        let p = r.canvas.pixel(600, 200).unwrap();
        let er = (24u32 * 110 + 12 * 146 + 128) >> 8;
        let eb = (28u32 * 110 + 16 * 146 + 128) >> 8;
        assert_eq!(p, Color(er as u8, er as u8, eb as u8));
        // 指标条区域（METRIC2_Y）在面板外（y=336 > 面板底 354？336 在面板内）
        // 面板区域 y 58..354：336 在内 → 也是面板底色
        assert_eq!(r.canvas.pixel(600, 340).unwrap(), Color(er as u8, er as u8, eb as u8));
        // 空快照 + None CPU 的面板也能画（不 panic）
        let (s2, p2) = empty_snap();
        r.draw_main(&v, &Interaction::default(), &s2, &p2);
    }

    #[test]
    fn solid_chip_extends_bg() {
        // 实底芯片：blit_text(bg=Some) 先铺 est_w × (size+8) 的底
        let mut r = renderer();
        r.blit_text(100, 100, "ab", Color(255, 255, 255), FONT_BODY, Some(Color(9, 8, 7)));
        // est_w = 1.1*20 + 12 = 34 → 100..134 宽、100..128 高全是芯片底
        assert_eq!(r.canvas.pixel(101, 101).unwrap(), Color(9, 8, 7));
        assert_eq!(r.canvas.pixel(133, 127).unwrap(), Color(9, 8, 7));
        assert_eq!(r.canvas.pixel(135, 101).unwrap(), Color(0, 0, 0)); // 画布底（未清屏为黑）
        assert_eq!(r.canvas.pixel(101, 129).unwrap(), Color(0, 0, 0));
    }
}
