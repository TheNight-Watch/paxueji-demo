//! 拍学机：实时对话、收藏进图鉴、知识卡片、联网查询芯片（快门定格只留给测试通道）。
//!
//! 定格的那一帧同时用于屏显和上行，孩子看到的就是模型看到的。「我拍了新照片」
//! 这句话要等定格帧随下一个 unit 上行之后再发，否则模型会对着上一帧讲。

use std::sync::Arc;
use std::time::{Duration, Instant};

use std::collections::VecDeque;

use o5_camera::PreviewFrame;
use o5_protocol::ParsedToolCall;
use o5_ui::{Image, KnowledgeCard};
use serde_json::Value;

use super::{album, App};

/// 收藏时屏上的卡片多久以内算「讲的就是这样东西」。
const CARD_FRESH: Duration = Duration::from_secs(90);
/// 收藏时还没卡片：这么久以内模型出的第一张卡片补给这条收藏。
const PENDING_CARD_TTL: Duration = Duration::from_secs(30);
/// 老师嘴上说了「收起来」：等这么久看工具调用来不来，不来就兜底收藏。
const SPEECH_COLLECT_WAIT: Duration = Duration::from_secs(3);
/// 这段时间内已经收藏过，就当老师说的是那一次（按键后的「收进图鉴啦」等）。
const SPEECH_COLLECT_WINDOW: Duration = Duration::from_secs(10);
/// 老师说这些话时视为「要收藏 / 已收藏」（孩子说「收起来」「拍照」「保存」时老师的应答）。
/// 不收单独的「保存」：讲知识时太常见（冰箱保存食物），只收「帮你保存」「保存好」这类动作说法。
const COLLECT_WORDS: [&str; 15] = [
    "收起来", "收进", "收好", "收藏", "存进", "存起来", "存好", "图鉴",
    "拍照", "拍下", "拍好", "拍一张", "帮你保存", "保存好", "保存下来",
];

/// 快门事件（v5 作为独立事件原样送入）。真机上只说「这是什么」时模型只描述画面，
/// 所以把讲解步骤直接写进事件，逼它讲知识点、以小问题收尾。
pub(super) const SHUTTER_PROMPT: &str = "【快门】小朋友刚拍了一张新照片。只讲这张新照片，之前没讲完的话题不用再接着讲。一共说三句话：第一句说出这是什么，同时调用 show_card；第二句讲一个小朋友会觉得好玩的知识点；第三句必须是一个问句，引导他继续观察或动手试试，比如“你数一数，它有几条腿？”。不要描述桌面、背景这些无关的东西。";

const SEARCH_CHIP_S: f64 = 30.0;
const FOUND_CHIP_S: f64 = 6.0;
/// 卡片没带来源时，借用这么久以内的一次搜索来源。
const SEARCH_SOURCE_TTL: Duration = Duration::from_secs(90);

/// 镜头是手动对焦的 M12 定焦头，按快门（尤其按实体键）时手会抖。快门不取「当下一帧」，
/// 而是从最近这段时间的预览里挑最清楚的一帧。
const PICK_WINDOW: Duration = Duration::from_millis(800);
const RECENT_CAP: usize = 10;
/// 低于这个清晰度提示孩子拿稳或离远一点（拉普拉斯方差，真机标定前的保守值）。
const BLUR_THRESHOLD: f64 = 25.0;

/// 「有人在说话」判定：unit 里任一 50ms 窗的电平高于这个值（dBFS）。
/// 真机可用环境变量 PAXUEJI_VOICE_DB 调（日志里有每次切换时的电平）。
const VOICE_DB_DEFAULT: f32 = -38.0;
/// 听到说话后这么久内上行实时画面（盖住「问完 → 模型开口」这段）。
const VOICE_HOLD: Duration = Duration::from_secs(6);

#[derive(Default)]
pub(super) struct Paxueji {
    pub recent: VecDeque<(Instant, PreviewFrame)>,
    pub frozen_jpeg: Option<String>,
    /// 定格帧已就位、还没把快门那句话发给模型。
    pub prompt_pending: bool,
    pub last_search_source: Option<(String, Instant)>,
    /// 快门时刻：第一句口播到达时记一次「快门→首句」延迟。
    pub shutter_at: Option<Instant>,
    /// 静音期间已记过一次「丢弃口播音频」（每次静音只记一次）。
    pub mute_logged: bool,
    /// 每次定格 / 回到取景加一：工具结果回来时照片已经换了，就不该再讲旧东西。
    pub photo_gen: u64,
    /// 测试通道注入的 16k 单声道 PCM：有数据时代替麦克风上行。
    pub inject: VecDeque<u8>,
    pub reconnects: u32,
    /// 屏上卡片出现的时刻（判断收藏时用不用它）。
    pub card_at: Option<Instant>,
    /// 等卡片的那条收藏（id, 收藏时刻）。
    pub pending_card: Option<(String, Instant)>,
    /// 最近一次听到小朋友说话（老师自己出声时不算）。
    pub voice_at: Option<Instant>,
    /// 当前是否在上行实时画面（只用于切换时记日志）。
    pub live_uplink: bool,
    /// 最近一次发起收藏（按键 / 工具 / 兜底）。
    pub last_collect_at: Option<Instant>,
}

/// 一个 unit（16k 单声道 s16）里最响的 50ms 窗电平（dBFS）。
pub(super) fn peak_window_db(pcm16: &[u8]) -> f32 {
    const WIN: usize = 800 * 2; // 50ms
    pcm16
        .chunks(WIN)
        .filter(|w| w.len() >= 2)
        .map(|w| {
            let (sum, n) = w.chunks_exact(2).fold((0f64, 0usize), |(s, n), b| {
                let v = f64::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0;
                (s + v * v, n + 1)
            });
            (10.0 * (sum / n as f64).max(1e-12).log10()) as f32
        })
        .fold(-120.0f32, f32::max)
}

fn voice_db_threshold() -> f32 {
    static T: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *T.get_or_init(|| {
        std::env::var("PAXUEJI_VOICE_DB")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(VOICE_DB_DEFAULT)
    })
}

/// 收藏从哪来：按键（含触屏「收藏」）还是模型调用 save_to_collection。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum CollectFrom {
    Button,
    Tool,
    /// 兜底：老师说了要收起来，但工具调用没来（模型没调 / 被服务端丢弃）。
    Speech,
}

/// 老师这句话是不是在说收藏。
pub(super) fn mentions_collect(text: &str) -> bool {
    COLLECT_WORDS.iter().any(|w| text.contains(w))
}

impl App {
    pub(super) fn ui_shutter(&self) {
        if self.state.is_frozen() {
            let mut p = self.paxueji.lock().unwrap();
            let gen = p.photo_gen + 1;
            let inject = std::mem::take(&mut p.inject);
            let reconnects = p.reconnects;
            let pending_card = p.pending_card.take();
            *p = Paxueji { photo_gen: gen, inject, reconnects, pending_card, ..Paxueji::default() };
            drop(p);
            self.state.set_frozen(None);
            self.stop_talking();
            return;
        }
        let Some((frame, score)) = self.sharpest_recent() else {
            self.add_sys("摄像头还没准备好，稍等一下再拍");
            return;
        };
        self.freeze_with(frame, score);
    }

    fn freeze_with(&self, frame: PreviewFrame, score: f64) {
        log::info!(target: "o5.main", "[拍学机] 快门取帧清晰度 {score:.1}");
        if score < BLUR_THRESHOLD {
            self.state.set_tool_chip("有点糊，拿稳或离远一点再拍", 5.0);
        }
        let quality = self.cfg.read().unwrap().video_jpeg_quality;
        let Some(b64) = frame.to_jpeg_b64(quality) else {
            self.add_sys("这张没拍好，再按一次试试");
            return;
        };
        let Some(img) = Image::from_rgb(frame.width, frame.height, frame.data) else {
            return;
        };
        {
            let mut p = self.paxueji.lock().unwrap();
            p.frozen_jpeg = Some(b64);
            p.prompt_pending = true;
            p.shutter_at = Some(Instant::now());
            p.photo_gen += 1;
        }
        self.state.set_frozen(Some(Arc::new(img)));
        self.stop_talking();
        log::info!(target: "o5.main", "[拍学机] 快门定格");
    }

    /// 测试注入：注入队列里有声音就整单元替换麦克风数据（不足补静音）。
    pub(super) fn injected_unit(&self, mic: Vec<u8>) -> Vec<u8> {
        let mut p = self.paxueji.lock().unwrap();
        if p.inject.is_empty() {
            return mic;
        }
        let n = mic.len().min(p.inject.len());
        let mut unit: Vec<u8> = p.inject.drain(..n).collect();
        unit.resize(mic.len(), 0);
        unit
    }

    pub(super) fn photo_gen(&self) -> u64 {
        self.paxueji.lock().unwrap().photo_gen
    }

    /// 工具结果回填前调用：发起时的照片已经换掉了，就让模型静默丢弃这条结果。
    pub(super) fn stale_tool_result(&self, gen_at_call: u64, name: &str) -> bool {
        let stale = self.photo_gen() != gen_at_call;
        if stale {
            log::info!(target: "o5.main", "[拍学机] 照片已换，丢弃过期的 {name} 结果");
        }
        stale
    }

    pub(super) fn note_muted_audio(&self) {
        let mut p = self.paxueji.lock().unwrap();
        if !std::mem::replace(&mut p.mute_logged, true) {
            log::info!(target: "o5.main", "[拍学机] 静音中，丢弃口播音频");
        }
    }

    /// 第一段口播文字到达时调用：快门后的第一句记一次延迟。
    pub(super) fn note_speech(&self) {
        if let Some(t) = self.paxueji.lock().unwrap().shutter_at.take() {
            log::info!(target: "o5.main", "[拍学机] 快门→首句 {}ms", t.elapsed().as_millis());
        }
    }

    /// 测试控制通道（环境变量 PAXUEJI_TEST_CTL 指向一个 FIFO）：真机自动化测试用，
    /// 正式启动（桌面图标）不设这个变量就不存在。每行一条命令：
    ///   collect | shutter | shutter_rgb <640x480 RGB 原始文件> | say <文字> |
    ///   say_pcm <16k 单声道 s16 原始音频，替代麦克风上行> | mute
    pub(super) fn spawn_test_control(self: &Arc<Self>) {
        use std::os::unix::fs::FileTypeExt;
        let Ok(path) = std::env::var("PAXUEJI_TEST_CTL") else { return };
        if !std::fs::metadata(&path).is_ok_and(|m| m.file_type().is_fifo()) {
            log::warn!(target: "o5.main", "[测试] {path} 不是 FIFO，测试通道不启用");
            return;
        }
        let weak = Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("pax-test-ctl".into()).spawn(move || loop {
            let Ok(text) = std::fs::read_to_string(&path) else {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            };
            let Some(app) = weak.upgrade() else { return };
            for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                log::info!(target: "o5.main", "[测试] {line}");
                app.run_test_command(line);
            }
        });
    }

    fn run_test_command(&self, line: &str) {
        let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
        match cmd {
            "shutter" => self.ui_shutter(),
            "collect" => self.ui_collect(),
            "shutter_rgb" => {
                if self.state.is_frozen() {
                    self.ui_shutter();
                }
                match std::fs::read(arg.trim()) {
                    Ok(data) if data.len() == 640 * 480 * 3 => {
                        let frame = PreviewFrame { width: 640, height: 480, data };
                        let score = sharpness(&frame);
                        self.freeze_with(frame, score);
                    }
                    other => log::warn!(target: "o5.main", "[测试] 读图失败 {arg}: {:?}", other.map(|d| d.len())),
                }
            }
            "say_pcm" => match std::fs::read(arg.trim()) {
                Ok(data) => {
                    let mut p = self.paxueji.lock().unwrap();
                    p.inject.extend(data);
                    p.inject.extend(std::iter::repeat_n(0u8, 32000));
                }
                Err(e) => log::warn!(target: "o5.main", "[测试] 读音频失败 {arg}: {e}"),
            },
            "say" => {
                if let Some(s) = self.session.lock().unwrap().as_ref() {
                    s.send_standalone_event(arg);
                }
            }
            "mute" => self.ui_toggle_mute(),
            _ => log::warn!(target: "o5.main", "[测试] 未知命令 {line}"),
        }
    }

    /// 播放期间麦克风是硬门控的（防回声自触发），孩子没法用说话打断，
    /// 所以按快门 / 再拍一张就是「打断」：清掉正在播的话，并让服务端让出话轮。
    fn stop_talking(&self) {
        let audio = self.audio.lock().unwrap();
        if audio.playing(0.5) {
            o5_perf::trace_ev!("interrupt", src = "shutter");
            audio.interrupt_playback();
            drop(audio);
            if let Some(s) = self.session.lock().unwrap().as_ref() {
                s.interrupt();
            }
        }
    }

    /// 实时取景时记下最近的预览帧（主循环约 10Hz 调用；定格中不记）。
    pub(super) fn remember_preview(&self, frame: &PreviewFrame) {
        if self.state.is_frozen() {
            return;
        }
        let mut p = self.paxueji.lock().unwrap();
        if p.recent.len() >= RECENT_CAP {
            p.recent.pop_front();
        }
        p.recent.push_back((Instant::now(), frame.clone()));
    }

    fn sharpest_recent(&self) -> Option<(PreviewFrame, f64)> {
        let mut p = self.paxueji.lock().unwrap();
        let frames = std::mem::take(&mut p.recent);
        drop(p);
        let newest = frames.back()?.0;
        frames
            .into_iter()
            .filter(|(t, _)| newest.duration_since(*t) <= PICK_WINDOW)
            .map(|(_, f)| {
                let s = sharpness(&f);
                (f, s)
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// mic 线程每 unit 调一次：记下小朋友是不是在说话（老师自己出声时的回声不算）。
    pub(super) fn note_voice(&self, pcm16: &[u8]) {
        let db = peak_window_db(pcm16);
        if db < voice_db_threshold() {
            return;
        }
        if self.audio.lock().unwrap().playing(0.5) {
            return;
        }
        let mut p = self.paxueji.lock().unwrap();
        if !p.live_uplink {
            log::info!(target: "o5.main", "[拍学机] 听到说话（{db:.0}dB），开始给老师看实时画面");
        }
        p.voice_at = Some(Instant::now());
    }

    /// 每个 unit 上行的画面（mic 线程每 unit 调一次）：
    /// - 定格时（测试通道）是照片；
    /// - 小朋友说话后 6 秒内是最近一帧实时预览（对准直接问「这是什么」）；
    /// - 其余时间是同尺寸灰图。
    ///
    /// 真机上一直给实时画面时，没人说话模型也会对着画面（尤其满屏文字）自己讲，
    /// 甚至把「我不该说话」的思考念出来并复读；提示词压不住，所以在代码里不给它看。
    /// 服务端要求同一会话帧尺寸不变（协议层的 8×8 黑帧占位会让它直接断会话），
    /// 所以实时帧和灰图都是 640×480。
    pub(super) fn uplink_frame(&self) -> Option<String> {
        static BLANK: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        let live = {
            let mut p = self.paxueji.lock().unwrap();
            if let Some(f) = p.frozen_jpeg.clone() {
                return Some(f);
            }
            let want = p.voice_at.is_some_and(|t| t.elapsed() < VOICE_HOLD);
            if want != p.live_uplink {
                p.live_uplink = want;
                if !want {
                    log::info!(target: "o5.main", "[拍学机] 安静了，画面切回灰图");
                }
            }
            p.recent
                .back()
                .filter(|(_, f)| want && f.width == 640 && f.height == 480)
                .map(|(_, f)| f.clone())
        };
        // 编码放在锁外（640×480 一秒一次，约十几毫秒）
        let quality = self.cfg.read().unwrap().video_jpeg_quality;
        if let Some(b64) = live.and_then(|f| f.to_jpeg_b64(quality)) {
            return Some(b64);
        }
        BLANK
            .get_or_init(|| {
                PreviewFrame { width: 640, height: 480, data: vec![128; 640 * 480 * 3] }.to_jpeg_b64(60)
            })
            .clone()
    }

    /// 会话被服务端异常断开时自动重连（最多连续 3 次，就绪后清零），
    /// 演示中遇到一次服务端抖动不至于卡在「点我重连」。
    pub(super) fn schedule_reconnect(&self) {
        let attempt = {
            let mut p = self.paxueji.lock().unwrap();
            p.reconnects += 1;
            p.reconnects
        };
        if attempt > 3 {
            log::warn!(target: "o5.main", "[拍学机] 连续重连 3 次失败，等孩子点「点我重连」");
            return;
        }
        let weak = self.weak.clone();
        let _ = std::thread::Builder::new().name("pax-reconnect".into()).spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            if let Some(app) = weak.upgrade() {
                if !app.session_running() {
                    log::info!(target: "o5.main", "[拍学机] 自动重连（第 {attempt} 次）");
                    app.start_session();
                }
            }
        });
    }

    pub(super) fn reset_reconnects(&self) {
        self.paxueji.lock().unwrap().reconnects = 0;
    }

    /// 定格帧随本 unit 上行后，补发快门那句话（只发一次）。
    pub(super) fn flush_shutter_prompt(&self, sess: &o5_session::O5Session) {
        let send = std::mem::take(&mut self.paxueji.lock().unwrap().prompt_pending);
        if send {
            sess.send_standalone_event(SHUTTER_PROMPT);
        }
    }

    /// show_card：只更新屏幕，立即回执（不布防开口兜底，模型此时本就在讲）。
    pub(super) fn handle_show_card(&self, call: &ParsedToolCall) {
        let card = parse_card(&o5_tools::parse_arguments(&call.arguments)).map(|mut c| {
            if c.source.is_none() {
                c.source = self.recent_search_source();
            }
            c
        });
        let reply = match card {
            Some(c) => {
                log::info!(target: "o5.main", "[拍学机] 卡片: {}", c.title);
                self.fill_pending_card(&c);
                self.paxueji.lock().unwrap().card_at = Some(Instant::now());
                self.state.set_card(Some(c));
                "卡片已显示在屏幕上，继续讲解即可。"
            }
            None => "[工具失败] show_card 需要 title 和 points",
        };
        if let Some(s) = self.session.lock().unwrap().as_ref() {
            s.send_tool_result(&call.id, reply);
        }
    }

    // ------------------------------------------------------------------
    // 收藏进图鉴
    // ------------------------------------------------------------------

    /// 启动时在后台把板子上的收藏读进来（期间新收藏的不会丢）。
    pub(super) fn spawn_album_load(&self) {
        let weak = self.weak.clone();
        let _ = std::thread::Builder::new().name("pax-album-load".into()).spawn(move || {
            let t0 = Instant::now();
            let dir = album::album_dir();
            let mut loaded = album::load_all(&dir);
            let Some(app) = weak.upgrade() else { return };
            let fresh: Vec<_> = app
                .state
                .snapshot()
                .album
                .iter()
                .filter(|e| !loaded.iter().any(|l| l.id == e.id))
                .cloned()
                .collect();
            let n = loaded.len();
            loaded.splice(0..0, fresh);
            app.state.set_album(loaded);
            log::info!(target: "o5.main", "[图鉴] 加载 {n} 条（{}，{}ms）", dir.display(), t0.elapsed().as_millis());
        });
    }

    /// 底部「收藏」按钮 / 实体键。
    pub(super) fn ui_collect(&self) {
        self.spawn_collect(CollectFrom::Button, None, None);
    }

    /// 模型调用 save_to_collection（参数里可带 thing / facts，旧名 title / points 也认）。
    pub(super) fn handle_collect_tool(&self, call: &ParsedToolCall) {
        let mut args = o5_tools::parse_arguments(&call.arguments);
        if let Some(obj) = args.as_object_mut() {
            for (new, old) in [("thing", "title"), ("facts", "points")] {
                if let Some(v) = obj.remove(new) {
                    obj.insert(old.to_string(), v);
                }
            }
        }
        let hint = parse_card(&args);
        self.spawn_collect(CollectFrom::Tool, hint, Some(call.id.clone()));
    }

    /// 编码、写盘放工作线程：工具调用来自会话读线程，不能占它。
    fn spawn_collect(&self, from: CollectFrom, hint: Option<KnowledgeCard>, call_id: Option<String>) {
        self.paxueji.lock().unwrap().last_collect_at = Some(Instant::now());
        let weak = self.weak.clone();
        let spawned = std::thread::Builder::new().name("pax-collect".into()).spawn(move || {
            if let Some(app) = weak.upgrade() {
                app.collect(from, hint, call_id);
            }
        });
        if let Err(e) = spawned {
            log::error!(target: "o5.main", "[图鉴] 收藏线程启动失败: {e}");
        }
    }

    fn collect(&self, from: CollectFrom, hint: Option<KnowledgeCard>, call_id: Option<String>) {
        let reply = |text: &str| {
            if let Some(id) = &call_id {
                self.backfill(id, text);
            }
        };
        let Some((frame, score)) = self.sharpest_recent_peek() else {
            self.state.set_tool_chip("摄像头还没准备好，等一下再收藏", 5.0);
            reply("[工具失败] 摄像头还没有画面，请小朋友稍等一下再说一次");
            return;
        };
        // 卡片：模型这次带来的 > 刚出现在屏上的 > 先空着等模型讲
        let card = hint.clone().or_else(|| {
            let fresh = self.paxueji.lock().unwrap().card_at.is_some_and(|t| t.elapsed() < CARD_FRESH);
            fresh.then(|| self.state.card()).flatten()
        });
        let dir = album::album_dir();
        let entry = match album::save(&dir, &frame, card.as_ref()) {
            Ok(e) => e,
            Err(err) => {
                log::warn!(target: "o5.main", "[图鉴] 收藏失败: {err}");
                self.state.set_tool_chip("没收进去，再试一次", 5.0);
                reply("[工具失败] 没存上，请小朋友再试一次");
                return;
            }
        };
        let id = entry.id.clone();
        self.state.push_album(entry);
        if let Some(c) = &hint {
            self.paxueji.lock().unwrap().card_at = Some(Instant::now());
            self.state.set_card(Some(c.clone()));
        }
        let n = self.state.album_len();
        log::info!(
            target: "o5.main",
            "[图鉴] 收藏 #{n} {id}（{from:?}，清晰度 {score:.1}，卡片 {}）",
            card.as_ref().map(|c| c.title.as_str()).unwrap_or("待补")
        );
        if card.is_none() {
            self.paxueji.lock().unwrap().pending_card = Some((id, Instant::now()));
        }
        let text = match (from, &card) {
            (CollectFrom::Tool, Some(_)) => format!("已收进图鉴，这是小朋友收集的第 {n} 个。用一句短话告诉他收好了，不用再介绍一遍。"),
            (CollectFrom::Tool, None) => format!("已收进图鉴（第 {n} 个），但还没有知识卡片：请马上调用 show_card 介绍它，再告诉小朋友收好了。"),
            (CollectFrom::Button, Some(c)) => format!("【收藏】小朋友按键把「{}」收进了图鉴，这是他收集的第 {n} 个。用一句短话为他高兴，不要再介绍一遍。", c.title),
            (CollectFrom::Button, None) => format!("【收藏】小朋友按键把镜头正中的东西收进了图鉴，这是他收集的第 {n} 个。先用一句话说出它是什么，同时调用 show_card，再告诉他“收进你的图鉴啦”。"),
            // 老师已经口头答应过了：有卡片就不再让它开口，没卡片才请它补一张
            (CollectFrom::Speech, Some(_)) => String::new(),
            (CollectFrom::Speech, None) => format!("【收藏】镜头正中的东西已经收进图鉴了（第 {n} 个），但还没有知识卡片。用一句话说出它是什么，同时调用 show_card。"),
        };
        match from {
            CollectFrom::Tool => reply(&text),
            _ if text.is_empty() => {}
            CollectFrom::Button | CollectFrom::Speech => {
                if let Some(s) = self.session.lock().unwrap().as_ref() {
                    s.send_standalone_event(&text);
                }
            }
        }
    }

    /// 每段口播结束时调用：老师说了「帮你收起来」之类，但 3 秒内没有任何收藏发生，
    /// 就直接收藏一次。模型调工具不可靠（真机上出现过被服务端当成 show_card 丢弃），
    /// 而它嘴上答应了，孩子就会等着看到「已收进图鉴」。
    pub(super) fn maybe_collect_from_speech(&self, text: &str) {
        if !mentions_collect(text) {
            return;
        }
        let said_at = Instant::now();
        let recent = move |app: &App| {
            app.paxueji
                .lock()
                .unwrap()
                .last_collect_at
                .is_some_and(|t| t + SPEECH_COLLECT_WINDOW > said_at)
        };
        if recent(self) {
            return;
        }
        let weak = self.weak.clone();
        let _ = std::thread::Builder::new().name("pax-speech-collect".into()).spawn(move || {
            std::thread::sleep(SPEECH_COLLECT_WAIT);
            let Some(app) = weak.upgrade() else { return };
            if recent(&app) {
                return;
            }
            log::info!(target: "o5.main", "[图鉴] 老师说要收藏但没调用工具，程序直接收藏");
            app.spawn_collect(CollectFrom::Speech, None, None);
        });
    }

    /// 等卡片的收藏：模型讲出卡片后补进图鉴（内存 + 板子上的 json）。
    fn fill_pending_card(&self, card: &KnowledgeCard) {
        let pending = {
            let mut p = self.paxueji.lock().unwrap();
            match p.pending_card.take() {
                Some((id, at)) if at.elapsed() < PENDING_CARD_TTL => Some(id),
                _ => None,
            }
        };
        let Some(id) = pending else { return };
        self.state.set_album_card(&id, card.clone());
        let card = card.clone();
        let _ = std::thread::Builder::new().name("pax-album-card".into()).spawn(move || {
            match album::set_card(&album::album_dir(), &id, &card) {
                Ok(()) => log::info!(target: "o5.main", "[图鉴] {id} 补上卡片: {}", card.title),
                Err(e) => log::warn!(target: "o5.main", "[图鉴] {id} 补卡片失败: {e}"),
            }
        });
    }

    /// 收藏取帧：最近一段预览里最清楚的一帧（不清空，取景照常）。
    fn sharpest_recent_peek(&self) -> Option<(PreviewFrame, f64)> {
        let frames: Vec<PreviewFrame> = {
            let p = self.paxueji.lock().unwrap();
            let newest = p.recent.back()?.0;
            p.recent
                .iter()
                .filter(|(t, _)| newest.duration_since(*t) <= PICK_WINDOW)
                .map(|(_, f)| f.clone())
                .collect()
        };
        frames
            .into_iter()
            .filter(|f| f.width == 640 && f.height == 480)
            .map(|f| {
                let s = sharpness(&f);
                (f, s)
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
    }

    pub(super) fn on_search_start(&self) {
        self.state.set_tool_chip("正在联网查…", SEARCH_CHIP_S);
    }

    pub(super) fn on_search_done(&self, result: &str) {
        match first_source_domain(result) {
            Some(domain) => {
                self.state
                    .set_tool_chip(&format!("查到了 · {domain}"), FOUND_CHIP_S);
                self.paxueji.lock().unwrap().last_search_source = Some((domain, Instant::now()));
            }
            None => self.state.set_tool_chip("没查到，换个问法试试", FOUND_CHIP_S),
        }
    }

    fn recent_search_source(&self) -> Option<String> {
        let p = self.paxueji.lock().unwrap();
        p.last_search_source
            .as_ref()
            .filter(|(_, at)| at.elapsed() < SEARCH_SOURCE_TTL)
            .map(|(d, _)| d.clone())
    }
}

/// 清晰度：画面中央一半区域亮度的拉普拉斯方差（越糊越小）。
pub(super) fn sharpness(f: &PreviewFrame) -> f64 {
    let (w, h) = (f.width as usize, f.height as usize);
    if w < 8 || h < 8 || f.data.len() < w * h * 3 {
        return 0.0;
    }
    let luma = |x: usize, y: usize| {
        let i = (y * w + x) * 3;
        (f.data[i] as f64 * 0.299) + (f.data[i + 1] as f64 * 0.587) + (f.data[i + 2] as f64 * 0.114)
    };
    let (x0, x1, y0, y1) = (w / 4, w * 3 / 4, h / 4, h * 3 / 4);
    let (mut sum, mut sq, mut n) = (0.0, 0.0, 0.0);
    for y in y0..y1 {
        for x in x0..x1 {
            let lap = 4.0 * luma(x, y) - luma(x - 1, y) - luma(x + 1, y) - luma(x, y - 1) - luma(x, y + 1);
            sum += lap;
            sq += lap * lap;
            n += 1.0;
        }
    }
    let mean = sum / n;
    sq / n - mean * mean
}

/// 会话断开时给孩子看的话（技术原因只进日志）。
pub(super) fn friendly_session_end(closed: bool, reason: &str) -> &'static str {
    const NET_HINTS: [&str; 5] = ["域名解析", "连接失败", "timed out", "超时", "Network"];
    if closed {
        "小松果老师下线了，点右上角「点我重连」"
    } else if NET_HINTS.iter().any(|h| reason.contains(h)) {
        "小松果老师没连上网，检查一下 WiFi，再点右上角「点我重连」"
    } else {
        "小松果老师走神了，点右上角「点我重连」再试一次"
    }
}

pub(super) fn parse_card(args: &Value) -> Option<KnowledgeCard> {
    let title = args.get("title")?.as_str()?.trim().to_string();
    // 真机上模型按 XML 参数出值，数组类型常被吐成裸字符串、服务端反序列化失败，
    // 所以声明成字符串、按分隔符切；兼容数组以防以后改回去。
    let raw: Vec<String> = match args.get("points")? {
        Value::Array(items) => items.iter().filter_map(|p| p.as_str().map(str::to_string)).collect(),
        Value::String(s) => s
            .split(['；', ';', '、', '\n', '|', '｜'])
            .map(str::to_string)
            .collect(),
        _ => return None,
    };
    let points: Vec<String> = raw
        .iter()
        .map(|p| p.trim().trim_start_matches(['·', '-', '•']).trim())
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    if title.is_empty() || points.is_empty() {
        return None;
    }
    let source = args
        .get("source")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(KnowledgeCard { title, points, source })
}

/// web_search 结果形如「1. 标题（https://baike.baidu.com/…）：摘要」，取第一条的域名。
pub(super) fn first_source_domain(result: &str) -> Option<String> {
    let start = result.find("http")?;
    let rest = &result[start..];
    let host = rest.split("://").nth(1)?;
    let host: String = host
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .collect();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    (!host.is_empty()).then_some(host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn card_needs_title_and_points() {
        let c = parse_card(&json!({"title": "银杏叶", "points": ["秋天变金黄", " "], "source": ""}))
            .unwrap();
        assert_eq!(c.points, vec!["秋天变金黄"]);
        assert_eq!(c.source, None);
        assert!(parse_card(&json!({"title": "银杏叶", "points": []})).is_none());
        let c = parse_card(&json!({"title": "电脑显示器", "points": "显示文字和图像；- 有很多小灯珠；"}))
            .unwrap();
        assert_eq!(c.points, vec!["显示文字和图像", "有很多小灯珠"]);
        assert!(parse_card(&json!({"points": ["a"]})).is_none());
    }

    #[test]
    fn sharpness_separates_detail_from_flat() {
        let (w, h) = (64u32, 48u32);
        let flat = PreviewFrame { width: w, height: h, data: vec![128; (w * h * 3) as usize] };
        let checker: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let v = if ((i % w) / 2 + (i / w) / 2) % 2 == 0 { 0 } else { 255 };
                [v, v, v]
            })
            .collect();
        let sharp = PreviewFrame { width: w, height: h, data: checker };
        assert_eq!(sharpness(&flat), 0.0);
        assert!(sharpness(&sharp) > BLUR_THRESHOLD * 100.0);
    }

    #[test]
    fn collect_words_in_teacher_speech() {
        assert!(mentions_collect("好嘞，这就帮你收起来。"));
        assert!(mentions_collect("收进你的图鉴啦，这是你的第一个宝贝！"));
        assert!(!mentions_collect("这是一顶报童帽，帽顶是圆圆的。"));
        assert!(!mentions_collect("冰箱能把食物保存得更久。"));
        assert!(mentions_collect("好的，帮你拍下来啦！"));
        assert!(mentions_collect("咔嚓，拍好啦！"));
        assert!(mentions_collect("好嘞，帮你保存好了。"));
        assert!(mentions_collect("没问题，我帮你拍照。"));
    }

    #[test]
    fn voice_peak_finds_short_loud_burst() {
        let quiet = vec![0u8; 32000];
        assert!(peak_window_db(&quiet) < -100.0);
        // 1 秒里只有 100ms 在说话（约 -20dBFS）：整段平均会被稀释，窗峰值不会
        let mut unit = vec![0u8; 32000];
        for (i, b) in unit.chunks_exact_mut(2).enumerate().skip(4000).take(1600) {
            let v: i16 = if i % 2 == 0 { 3300 } else { -3300 };
            b.copy_from_slice(&v.to_le_bytes());
        }
        let db = peak_window_db(&unit);
        assert!((-21.0..-19.0).contains(&db), "{db}");
        assert!(db > VOICE_DB_DEFAULT);
    }

    #[test]
    fn network_failure_reads_as_wifi_hint() {
        assert!(friendly_session_end(false, "连接失败: 域名解析失败").contains("WiFi"));
        assert!(friendly_session_end(false, "server_error").contains("走神"));
        assert!(friendly_session_end(true, "").contains("下线"));
    }

    #[test]
    fn source_domain_from_search_text() {
        let r = "搜到 2 条（来源 tavily）：\n1. 银杏（https://www.baike.com/wiki/银杏）：摘要";
        assert_eq!(first_source_domain(r).as_deref(), Some("baike.com"));
        assert_eq!(first_source_domain("[工具失败] 超时"), None);
    }
}
