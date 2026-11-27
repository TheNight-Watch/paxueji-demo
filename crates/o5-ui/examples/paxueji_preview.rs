//! 拍学机界面离线预览：用真字体把各个界面状态渲染成 640x480 原始 RGB，供 PC 上肉眼检查布局。
//!
//! cargo run -p o5-ui --example paxueji_preview -- <字体.otf> <背景.rgb|-> <输出目录>

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use o5_perf::{PerfSnapshot, Timing};
use o5_ui::{
    AlbumEntry, DeviceInfo, FontSet, Image, Interaction, KnowledgeCard, Renderer, SessionPhase,
    SharedUiState,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [font, bg, out] = <[String; 3]>::try_from(args).expect("用法: <字体> <背景.rgb|-> <输出目录>");
    let fonts = FontSet::load(&[PathBuf::from(font)]).expect("字体加载失败");
    let bg = (bg != "-")
        .then(|| Image::from_rgb(640, 480, std::fs::read(&bg).expect("读背景失败")).expect("背景须为 640x480 RGB"))
        .map(Arc::new);
    let mut r = Renderer::new(640, 480, fonts, DeviceInfo::default());
    let snap = Arc::new(Timing::new()).snapshot();
    let perf = PerfSnapshot::default();

    let st = SharedUiState::new();
    st.set_session_state(SessionPhase::Ready);
    st.set_mode("omni");
    st.set_cam_preview(bg.as_deref().cloned());

    let mut shoot = |name: &str, st: &SharedUiState, inter: &Interaction| {
        r.draw_frame(&st.snapshot(), inter, Instant::now(), &snap, &perf);
        std::fs::write(format!("{out}/{name}.rgb"), &r.canvas.data).unwrap();
    };
    let main = Interaction::default();

    shoot("1-取景", &st, &main);

    st.set_frozen(bg.clone());
    std::thread::sleep(Duration::from_millis(60));
    shoot("2-快门闪白", &st, &main);

    std::thread::sleep(Duration::from_millis(500));
    st.set_think_active(true);
    shoot("3-老师在看", &st, &main);

    st.set_think_active(false);
    st.add_user("这是什么呀？", true);
    st.add_model("这是一片银杏叶！你看，它像不像一把小扇子？银杏树是地球上非常古老的树，恐龙时代就有它啦。");
    st.set_card(Some(KnowledgeCard {
        title: "银杏叶".into(),
        points: vec!["形状像小扇子".into(), "秋天会变成金黄色".into(), "恐龙时代就有了".into()],
        source: None,
    }));
    shoot("4-定格讲解", &st, &main);

    st.close_model_line();
    st.add_user("银杏树能活多少年？", true);
    st.set_tool_chip("正在联网查…", 30.0);
    shoot("5-联网查询", &st, &main);

    st.set_tool_chip("查到了 · baike.com", 6.0);
    st.set_card(Some(KnowledgeCard {
        title: "银杏树的寿命".into(),
        points: vec!["能活一千年以上".into(), "被叫作活化石".into()],
        source: Some("baike.com".into()),
    }));
    st.add_model("我查到的是，银杏树能活一千多年呢！比你爷爷的爷爷的爷爷还要老。");
    shoot("6-查到结果", &st, &main);

    st.set_muted(true);
    st.set_session_state(SessionPhase::Failed);
    st.add_sys("小松果老师走神了，点右上角「点我重连」再试一次");
    shoot("7-静音与断线", &st, &main);

    st.set_volume(60);
    let menu = Interaction { menu_open: true, ..Default::default() };
    shoot("8-设置页", &st, &menu);

    // —— 图鉴 ——
    let album = Interaction { album_open: true, ..Default::default() };
    shoot("12-空图鉴", &st, &album);

    st.set_muted(false);
    st.set_session_state(SessionPhase::Ready);
    st.set_frozen(None);
    st.set_cam_preview(bg.as_deref().cloned());
    st.add_user("帮我收起来！", true);
    let thumb = Arc::new(
        bg.as_deref().cloned().unwrap_or_else(|| Image::new(640, 480)).scaled(144, 108),
    );
    let names = [
        "银杏叶", "苹果", "小汽车", "向日葵", "企鹅绘本", "陀螺", "放大镜", "松果", "瓢虫", "铅笔",
    ];
    let entries: Vec<AlbumEntry> = names
        .iter()
        .enumerate()
        .map(|(i, n)| AlbumEntry {
            id: format!("{i}"),
            saved_at: format!("11月27日 19:{:02}", 30 - i),
            card: (i != 1).then(|| KnowledgeCard {
                title: n.to_string(),
                points: vec!["形状像小扇子".into(), "秋天会变成金黄色".into()],
                source: None,
            }),
            thumb: Arc::clone(&thumb),
            photo_path: "/nonexistent.jpg".into(),
        })
        .collect();
    st.set_album(entries[1..].to_vec());
    st.push_album(entries[0].clone());
    std::thread::sleep(Duration::from_millis(120));
    shoot("9-收藏飞入", &st, &main);
    std::thread::sleep(Duration::from_millis(900));
    shoot("10-已收进图鉴", &st, &main);

    shoot("11-图鉴网格", &st, &album);
    let page2 = Interaction { album_open: true, album_page: 1, ..Default::default() };
    shoot("13-图鉴第二页", &st, &page2);
    let detail = Interaction {
        album_open: true,
        album_sel: Some(0),
        album_photo: bg.clone().map(|b| ("0".to_string(), b)),
        ..Default::default()
    };
    shoot("14-图鉴详情", &st, &detail);
    let detail2 = Interaction { album_open: true, album_sel: Some(1), ..Default::default() };
    shoot("15-详情无卡片", &st, &detail2);
}
