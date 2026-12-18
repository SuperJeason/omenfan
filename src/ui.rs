//! GPUI 界面：瑞士极简浅色风。
//! 顶部读数与热区概览 → 自动/手动模式切换 → 手动滑块（仅手动页）
//! → 双/三风扇独立读数与趋势线 → 实时温控曲线图 → 紧凑状态底栏。

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    canvas, div, linear_color_stop, linear_gradient, point, px, quad, relative, rgb, rgba, size,
    transparent_black, App, Background, BorderStyle, Bounds, ClickEvent, Context, Corners, Edges,
    FontFeatures, FontWeight, Hsla, LineCap, LineJoin, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PathBuilder, PathStyle, Pixels, Point, Render, Rgba, StrokeOptions,
    TitlebarOptions, Window, WindowBounds, WindowOptions,
};

use crate::engine::{
    clamp_pct, curve_for, Command, EngineHandle, Mode, Phase, Snapshot, AUTO_CURVE,
    EC_LOW_TEMP_CAP,
};
use crate::update;
use crate::win;
use crate::tray;

// ───────────────────────── 瑞士极简浅色色板 ─────────────────────────

const BG: u32 = 0xF7F6F3; // 暖白纸面底
const SURFACE: u32 = 0xFFFFFF; // 纯白卡片
const WELL: u32 = 0xECEAE3; // 凹槽/分段控件底
const BORDER: u32 = 0xE5E3DC; // 细发丝线边框
const BORDER_STRONG: u32 = 0xD7D4CB; // 激活态边框
const GRID_LINE: u32 = 0xEFECE6; // 图表浅网格线
const GRID_AXIS: u32 = 0xDFDDD5; // 图表坐标轴线
const TRACK: u32 = 0xE8E5DE; // 滑块与进度条底轨

const INK: u32 = 0x161618; // 主文字（深炭黑）
const INK_SOFT: u32 = 0x3D3C39; // 次正文
const MUTED: u32 = 0x6D6B65; // 标签灰
const FAINT: u32 = 0x9B9890; // 刻度与辅助说明

// 克制的信号色：仅用于表达当前模式状态
const AUTO_MAIN: u32 = 0x1B5EBF; // 瑞士钴蓝
const AUTO_TINT: u32 = 0xEAF1FC;
const AUTO_BORDER: u32 = 0xC6DAF8;

const MANUAL_MAIN: u32 = 0xC2570A; // 精密焦琥珀
const MANUAL_TINT: u32 = 0xFCF0E6;
const MANUAL_BORDER: u32 = 0xF3D0B5;

const MAX_MAIN: u32 = 0xC92A2A; // 信号朱红
const MAX_TINT: u32 = 0xFDECEC;
const MAX_BORDER: u32 = 0xF6C7C7;

const FAN2_COLOR: u32 = 0x7A828E; // 副风扇曲线与指示色

const CJK_FONT: &str = "Microsoft YaHei UI";
const NUM_FONT: &str = "Segoe UI";

const WINDOW_W: f32 = 456.0;
const WINDOW_H_AUTO: f32 = 470.0;
const WINDOW_H_MANUAL: f32 = 572.0;

fn window_height(mode: Mode) -> f32 {
    match mode {
        Mode::Manual => WINDOW_H_MANUAL,
        _ => WINDOW_H_AUTO,
    }
}

#[derive(Clone, Copy)]
struct ModePalette {
    main: u32,
    tint: u32,
    border: u32,
}

fn mode_palette(snap: &Snapshot) -> ModePalette {
    match (&snap.phase, snap.mode) {
        (Phase::Starting, _) => ModePalette {
            main: MUTED,
            tint: WELL,
            border: BORDER,
        },
        (Phase::Failed(_), _) => ModePalette {
            main: MAX_MAIN,
            tint: MAX_TINT,
            border: MAX_BORDER,
        },
        (Phase::Ready, Mode::Auto) => ModePalette {
            main: AUTO_MAIN,
            tint: AUTO_TINT,
            border: AUTO_BORDER,
        },
        (Phase::Ready, Mode::Manual) => ModePalette {
            main: MANUAL_MAIN,
            tint: MANUAL_TINT,
            border: MANUAL_BORDER,
        },
    }
}

fn with_alpha(hex_rgb: u32, alpha: u8) -> Rgba {
    rgba((hex_rgb << 8) | (alpha as u32))
}

fn tabular_nums() -> FontFeatures {
    FontFeatures(Arc::new(vec![("tnum".into(), 1)]))
}

#[derive(Clone, PartialEq, Debug)]
enum UpdateState {
    Idle,
    Checking,
    Latest,
    Available { version: String, url: String },
    Failed(String),
}

pub fn run(engine: EngineHandle, title: &'static str, demo: bool) {
    let EngineHandle { tx, snapshot, ack } = engine;
    let exit_requested = Arc::new(AtomicBool::new(false));
    tray::start(
        snapshot.clone(),
        exit_requested.clone(),
        title.to_string(),
    );
    let exit_for_window = exit_requested.clone();

    gpui_platform::application().run(move |cx: &mut App| {
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        // 退出时引擎不再改写档位：手动档保留当前设定
        let quit_tx = tx.clone();
        cx.on_app_quit(move |_cx| {
            let _ = quit_tx.send(Command::Quit);
            let _ = ack.recv_timeout(Duration::from_secs(3));
            async {}
        })
        .detach();

        let initial_mode = snapshot
            .lock()
            .map(|g| g.mode)
            .unwrap_or(Mode::Auto);
        let bounds = Bounds::centered(
            None,
            size(px(WINDOW_W), px(window_height(initial_mode))),
            cx,
        );
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                is_resizable: false,
                titlebar: Some(TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                let exit_flag = exit_for_window.clone();
                window.on_window_should_close(cx, move |_window, _cx| {
                    if exit_flag.load(Ordering::SeqCst) {
                        true
                    } else {
                        win::hide_window(title);
                        false
                    }
                });
                cx.new(|cx| FanApp::new(snapshot, tx, cx, demo, title))
            },
        )
        .detach_and_log_err(cx);

        cx.activate(true);
    });
}

struct FanApp {
    snapshot: Arc<Mutex<Snapshot>>,
    tx: Sender<Command>,
    snap: Snapshot,
    slider_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    dragging: bool,
    /// 用户刚拖到的目标值；等后台快照追上来再清掉，避免滑块回跳
    local_target: Option<i32>,
    /// 刚切换的目标模式；等后台快照追上来再清掉，避免标签/窗口高度回跳
    pending_mode: Option<Mode>,
    pending_auto_update: Option<bool>,
    demo: bool,
    settings_open: bool,
    autostart: bool,
    autostart_error: Option<String>,
    update: UpdateState,
    window_title: &'static str,
    was_minimized: bool,
    tnum: FontFeatures,
}

impl FanApp {
    fn new(
        snapshot: Arc<Mutex<Snapshot>>,
        tx: Sender<Command>,
        cx: &mut Context<Self>,
        demo: bool,
        window_title: &'static str,
    ) -> Self {
        let snap = snapshot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| Snapshot::initial());

        // 轮询后台快照（200 ms 一次，值没变不重绘）
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            let updated = this.update(cx, |this, cx| {
                let minimized = win::is_window_hidden_or_minimized(this.window_title);
                let became_visible = !minimized && this.was_minimized;
                this.was_minimized = minimized;
                if minimized {
                    return;
                }
                let Ok(fresh) = this.snapshot.lock().map(|g| g.clone()) else {
                    return;
                };
                let mut changed = fresh != this.snap || became_visible;
                if fresh != this.snap {
                    this.snap = fresh;
                }
                if let Some(pm) = this.pending_mode {
                    if this.snap.mode == pm {
                        this.pending_mode = None;
                    } else {
                        this.snap.mode = pm;
                        changed = true;
                    }
                }
                if let Some(v) = this.pending_auto_update {
                    if this.snap.auto_check_update == v {
                        this.pending_auto_update = None;
                    } else {
                        this.snap.auto_check_update = v;
                        changed = true;
                    }
                }
                if let Some(t) = this.local_target {
                    let caught_up = this.snap.mode == Mode::Manual && this.snap.last_manual == t;
                    if caught_up || this.snap.mode != Mode::Manual {
                        this.local_target = None;
                    }
                }
                if changed {
                    cx.notify();
                }
            });
            if updated.is_err() {
                break;
            }
        })
        .detach();

        let autostart = if demo { false } else { win::is_autostart_enabled() };
        let was_minimized = win::is_window_hidden_or_minimized(window_title);
        let mut app = FanApp {
            snapshot,
            tx,
            snap,
            slider_bounds: Rc::new(Cell::new(None)),
            dragging: false,
            local_target: None,
            pending_mode: None,
            pending_auto_update: None,
            demo,
            settings_open: false,
            autostart,
            autostart_error: None,
            update: UpdateState::Idle,
            window_title,
            was_minimized,
            tnum: tabular_nums(),
        };
        if app.snap.auto_check_update && !demo {
            app.start_update_check(cx);
        }
        app
    }

    fn slider_value(&self) -> i32 {
        if let Some(t) = self.local_target {
            return clamp_pct(t);
        }
        match self.snap.mode {
            Mode::Manual => clamp_pct(self.snap.last_manual),
            _ if self.snap.shown >= 0 => clamp_pct(self.snap.shown),
            _ => clamp_pct(self.snap.last_manual),
        }
    }

    fn value_at(&self, x: Pixels) -> Option<i32> {
        let bounds = self.slider_bounds.get()?;
        let width = f32::from(bounds.size.width);
        if width <= 0.0 {
            return None;
        }
        let rel = (f32::from(x - bounds.origin.x) / width).clamp(0.0, 1.0);
        let snapped = (rel * 100.0 / 5.0).round() * 5.0;
        Some(clamp_pct(snapped as i32))
    }

    fn drag_to(&mut self, x: Pixels, cx: &mut Context<Self>) {
        if !self.snap.ready() {
            return;
        }
        let Some(v) = self.value_at(x) else { return };
        if self.local_target != Some(v) || self.snap.mode != Mode::Manual {
            self.local_target = Some(v);
            let _ = self.tx.send(Command::Manual(v));
            cx.notify();
        }
    }

    fn send_mode(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        if !self.snap.ready() {
            return;
        }
        self.dragging = false;
        match mode {
            Mode::Auto => {
                self.local_target = None;
                self.snap.mode = Mode::Auto;
                let _ = self.tx.send(Command::Auto);
            }
            Mode::Manual => {
                let target = clamp_pct(self.snap.last_manual);
                self.local_target = Some(target);
                self.snap.mode = Mode::Manual;
                self.snap.last_manual = target;
                let _ = self.tx.send(Command::Manual(target));
            }
        }
        self.pending_mode = Some(mode);
        window.resize(size(px(WINDOW_W), px(window_height(mode))));
        cx.notify();
    }

    fn start_update_check(&mut self, cx: &mut Context<Self>) {
        if matches!(self.update, UpdateState::Checking) {
            return;
        }
        self.update = UpdateState::Checking;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async { update::check_latest() })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.update = match result {
                    Ok(release) => {
                        if update::is_newer(&release.version, env!("CARGO_PKG_VERSION")) {
                            UpdateState::Available {
                                version: release.version,
                                url: release.url,
                            }
                        } else {
                            UpdateState::Latest
                        }
                    }
                    Err(e) => UpdateState::Failed(e),
                };
                if !win::is_window_hidden_or_minimized(this.window_title) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn toggle_autostart(&mut self, cx: &mut Context<Self>) {
        let next = !self.autostart;
        if self.demo {
            self.autostart = next;
            self.autostart_error = None;
        } else {
            match win::set_autostart(next) {
                Ok(()) => {
                    self.autostart = next;
                    self.autostart_error = None;
                }
                Err(e) => {
                    self.autostart = win::is_autostart_enabled();
                    self.autostart_error = Some(e);
                }
            }
        }
        cx.notify();
    }

    fn toggle_auto_update(&mut self, cx: &mut Context<Self>) {
        let next = !self.snap.auto_check_update;
        self.snap.auto_check_update = next;
        self.pending_auto_update = Some(next);
        let _ = self.tx.send(Command::SetAutoCheckUpdate(next));
        if next && !self.demo && matches!(self.update, UpdateState::Idle | UpdateState::Failed(_)) {
            self.start_update_check(cx);
        } else {
            cx.notify();
        }
    }
}

// ───────────────────────── 矢量绘图工具 ─────────────────────────

fn stroke_builder(width: f32) -> PathBuilder {
    PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        miter_limit: 4.0,
    }))
}

fn paint_circle(
    window: &mut Window,
    center: Point<Pixels>,
    radius: f32,
    bg: impl Into<Background>,
    border_width: f32,
    border_color: impl Into<Hsla>,
) {
    let r = px(radius);
    window.paint_quad(quad(
        Bounds::new(
            point(center.x - r, center.y - r),
            size(px(radius * 2.0), px(radius * 2.0)),
        ),
        Corners::all(r),
        bg,
        Edges::all(px(border_width)),
        border_color,
        BorderStyle::Solid,
    ));
}

fn paint_hline(window: &mut Window, x0: Pixels, x1: Pixels, y: Pixels, color: Rgba, dashed: bool) {
    let mut pb = PathBuilder::stroke(px(1.0));
    if dashed {
        pb = pb.dash_array(&[px(2.5), px(3.0)]);
    }
    pb.move_to(point(x0, y));
    pb.line_to(point(x1, y));
    if let Ok(path) = pb.build() {
        window.paint_path(path, color);
    }
}

fn paint_vline(window: &mut Window, x: Pixels, y0: Pixels, y1: Pixels, color: Rgba, dashed: bool) {
    let mut pb = PathBuilder::stroke(px(1.0));
    if dashed {
        pb = pb.dash_array(&[px(2.5), px(3.0)]);
    }
    pb.move_to(point(x, y0));
    pb.line_to(point(x, y1));
    if let Ok(path) = pb.build() {
        window.paint_path(path, color);
    }
}

/// 绘制风扇历史趋势线（主风扇实线 + 渐变面积，副风扇虚线）。
fn paint_sparkline(
    bounds: Bounds<Pixels>,
    duty_history: &[u8],
    fan1_history: &[u8],
    accent_hex: u32,
    window: &mut Window,
) {
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    if w <= 8.0 || h <= 8.0 {
        return;
    }

    let pad_t = 6.0;
    let pad_b = 6.0;
    let pad_l = 2.0;
    let pad_r = 6.0;
    let plot_w = (w - pad_l - pad_r).max(1.0);
    let plot_h = (h - pad_t - pad_b).max(1.0);

    let x_left = bounds.origin.x + px(pad_l);
    let x_right = bounds.origin.x + px(pad_l + plot_w);
    let y_of = |pct: f32| bounds.origin.y + px(pad_t + (1.0 - pct.clamp(0.0, 100.0) / 100.0) * plot_h);

    // 100% / 50% / 0% 浅基准线
    paint_hline(window, x_left, x_right, y_of(100.0), rgb(GRID_LINE), false);
    paint_hline(window, x_left, x_right, y_of(50.0), rgb(GRID_LINE), true);
    paint_hline(window, x_left, x_right, y_of(0.0), rgb(GRID_AXIS), false);

    if duty_history.len() < 2 {
        return;
    }

    let map_points = |series: &[u8]| -> Vec<Point<Pixels>> {
        let n = series.len();
        let denom = (n - 1).max(1) as f32;
        series
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                let x = bounds.origin.x + px(pad_l + (i as f32 / denom) * plot_w);
                let y = y_of(v as f32);
                point(x, y)
            })
            .collect()
    };

    let pts0 = map_points(duty_history);

    // 主风扇下方极淡渐变填充
    let mut area = PathBuilder::fill();
    area.move_to(point(pts0[0].x, y_of(0.0)));
    for &p in &pts0 {
        area.line_to(p);
    }
    if let Some(&last) = pts0.last() {
        area.line_to(point(last.x, y_of(0.0)));
    }
    area.close();
    if let Ok(path) = area.build() {
        window.paint_path(
            path,
            linear_gradient(
                180.0,
                linear_color_stop(with_alpha(accent_hex, 0x26), 0.0),
                linear_color_stop(with_alpha(accent_hex, 0x03), 1.0),
            ),
        );
    }

    // 副风扇虚线（若有）
    if fan1_history.len() >= 2 {
        let pts1 = map_points(fan1_history);
        let mut line1 = stroke_builder(1.25).dash_array(&[px(3.0), px(2.5)]);
        line1.move_to(pts1[0]);
        for &p in &pts1[1..] {
            line1.line_to(p);
        }
        if let Ok(path) = line1.build() {
            window.paint_path(path, with_alpha(FAN2_COLOR, 0xD0));
        }
    }

    // 主风扇主折线
    let mut line0 = stroke_builder(1.8);
    line0.move_to(pts0[0]);
    for &p in &pts0[1..] {
        line0.line_to(p);
    }
    if let Ok(path) = line0.build() {
        window.paint_path(path, rgb(accent_hex));
    }

    // 最右侧实时端点圆点
    if let Some(&last) = pts0.last() {
        paint_circle(window, last, 3.2, rgb(accent_hex), 1.4, rgb(SURFACE));
    }
}

/// 绘制温控曲线图（40–100 °C × 0–100%）并标注实时工况点。
fn paint_temp_curve(
    bounds: Bounds<Pixels>,
    zone_c: f64,
    shown: i32,
    mode: Mode,
    accent_hex: u32,
    window: &mut Window,
) {
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    if w <= 12.0 || h <= 12.0 {
        return;
    }

    const TEMP_MIN: f32 = 40.0;
    const TEMP_MAX: f32 = 100.0;

    let pad_t = 8.0;
    let pad_b = 8.0;
    let pad_l = 4.0;
    let pad_r = 8.0;
    let plot_w = (w - pad_l - pad_r).max(1.0);
    let plot_h = (h - pad_t - pad_b).max(1.0);

    let tx = |c: f32| {
        bounds.origin.x
            + px(pad_l + ((c.clamp(TEMP_MIN, TEMP_MAX) - TEMP_MIN) / (TEMP_MAX - TEMP_MIN)) * plot_w)
    };
    let ty = |d: f32| {
        bounds.origin.y + px(pad_t + (1.0 - d.clamp(0.0, 100.0) / 100.0) * plot_h)
    };

    let x_left = tx(TEMP_MIN);
    let x_right = tx(TEMP_MAX);
    let y_top = ty(100.0);
    let y_bottom = ty(0.0);

    // 水平参考网格线（0 / 25 / 50 / 75 / 100%）
    for pct in [100.0, 75.0, 50.0, 25.0] {
        paint_hline(window, x_left, x_right, ty(pct), rgb(GRID_LINE), false);
    }
    paint_hline(window, x_left, x_right, y_bottom, rgb(GRID_AXIS), false);

    // 垂直网格线（55 / 70 / 85 °C）
    for temp in [55.0, 70.0, 85.0] {
        paint_vline(window, tx(temp), y_top, y_bottom, rgb(GRID_LINE), false);
    }

    // 完整折线点（从 40°C 平延至第一个拐点 45°C）
    let mut curve_pts: Vec<Point<Pixels>> = Vec::with_capacity(AUTO_CURVE.len() + 1);
    curve_pts.push(point(tx(TEMP_MIN), ty(AUTO_CURVE[0].1 as f32)));
    for &(t, d) in &AUTO_CURVE {
        curve_pts.push(point(tx(t as f32), ty(d as f32)));
    }

    let is_auto = mode == Mode::Auto;
    let curve_hex = if is_auto { AUTO_MAIN } else { FAINT };

    // 曲线下方浅渐变面积
    let mut fill_pb = PathBuilder::fill();
    fill_pb.move_to(point(x_left, y_bottom));
    for &p in &curve_pts {
        fill_pb.line_to(p);
    }
    fill_pb.line_to(point(x_right, y_bottom));
    fill_pb.close();
    if let Ok(path) = fill_pb.build() {
        let top_alpha = if is_auto { 0x24 } else { 0x14 };
        window.paint_path(
            path,
            linear_gradient(
                180.0,
                linear_color_stop(with_alpha(curve_hex, top_alpha), 0.0),
                linear_color_stop(with_alpha(curve_hex, 0x02), 1.0),
            ),
        );
    }

    // 曲线主体描边
    let mut stroke_pb = stroke_builder(if is_auto { 2.0 } else { 1.5 });
    stroke_pb.move_to(curve_pts[0]);
    for &p in &curve_pts[1..] {
        stroke_pb.line_to(p);
    }
    if let Ok(path) = stroke_pb.build() {
        window.paint_path(path, rgb(curve_hex));
    }

    // 控制拐点小圆环
    for &(t, d) in &AUTO_CURVE {
        paint_circle(
            window,
            point(tx(t as f32), ty(d as f32)),
            2.1,
            rgb(SURFACE),
            1.1,
            rgb(curve_hex),
        );
    }

    // 实时工况定位十字线与工况点
    if zone_c > 0.0 {
        let cx_pt = tx(zone_c as f32);
        let target_duty = curve_for(zone_c) as f32;
        let cy_curve = ty(target_duty);

        // 垂直温度投影虚线
        paint_vline(
            window,
            cx_pt,
            y_top,
            y_bottom,
            with_alpha(accent_hex, 0x55),
            true,
        );

        if is_auto {
            // 水平目标转速引导线
            paint_hline(
                window,
                x_left,
                cx_pt,
                cy_curve,
                with_alpha(AUTO_MAIN, 0x48),
                true,
            );
            // 光晕 + 实心工况点
            let pt = point(cx_pt, cy_curve);
            paint_circle(
                window,
                pt,
                7.5,
                with_alpha(AUTO_MAIN, 0x26),
                0.0,
                transparent_black(),
            );
            paint_circle(window, pt, 4.0, rgb(AUTO_MAIN), 1.6, rgb(SURFACE));
        } else {
            // 手动 / 最大模式下：曲线上标空心参考点，实际转速处标醒目实心点
            paint_circle(
                window,
                point(cx_pt, cy_curve),
                3.0,
                rgb(SURFACE),
                1.4,
                rgb(MUTED),
            );
            if shown >= 0 {
                let cy_actual = ty(shown as f32);
                paint_hline(
                    window,
                    x_left,
                    x_right,
                    cy_actual,
                    with_alpha(accent_hex, 0x48),
                    true,
                );
                let pt = point(cx_pt, cy_actual);
                paint_circle(
                    window,
                    pt,
                    7.5,
                    with_alpha(accent_hex, 0x28),
                    0.0,
                    transparent_black(),
                );
                paint_circle(window, pt, 4.0, rgb(accent_hex), 1.6, rgb(SURFACE));
            }
        }
    }
}

// ───────────────────────── 子组件 ─────────────────────────

/// 单个风扇读数行（名称 + 数值 + 极细进度条）。
fn fan_meter_row(
    label: &'static str,
    duty: i32,
    bar_color: u32,
    tnum: FontFeatures,
) -> impl IntoElement {
    let valid = duty >= 0;
    let frac = if valid {
        (duty.clamp(0, 100) as f32) / 100.0
    } else {
        0.0
    };
    let text = if valid {
        format!("{duty}%")
    } else {
        "—".into()
    };

    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .w_full()
        .child(
            div()
                .flex()
                .flex_row()
                .items_baseline()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .size(px(6.))
                                .rounded_full()
                                .bg(rgb(if valid { bar_color } else { BORDER_STRONG })),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .line_height(px(14.))
                                .text_color(rgb(MUTED))
                                .child(label),
                        ),
                )
                .child(
                    div()
                        .font_family(NUM_FONT)
                        .font_features(tnum)
                        .text_size(px(14.))
                        .line_height(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(if valid { INK } else { FAINT }))
                        .child(text),
                ),
        )
        .child(
            div()
                .w_full()
                .h(px(3.5))
                .rounded_full()
                .bg(rgb(TRACK))
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(relative(frac))
                        .rounded_full()
                        .bg(rgb(bar_color)),
                ),
        )
}

fn setting_row(
    title: &'static str,
    subtitle: &'static str,
    switch: impl IntoElement,
) -> impl IntoElement {
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .min_w_0()
                .child(
                    div()
                        .text_size(px(12.5))
                        .line_height(px(16.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(INK))
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .line_height(px(14.))
                        .text_color(rgb(FAINT))
                        .child(subtitle),
                ),
        )
        .child(switch)
}

impl Render for FanApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ready = self.snap.ready();
        let pal = mode_palette(&self.snap);
        let tnum = self.tnum.clone();

        let has_duty = ready && self.snap.shown >= 0;
        let hero_text = if has_duty {
            self.snap.shown.to_string()
        } else {
            "—".to_string()
        };

        let badge_text: String = match (&self.snap.phase, self.snap.mode) {
            (Phase::Starting, _) => "正在初始化…".into(),
            (Phase::Failed(_), _) => "接口未就绪".into(),
            (Phase::Ready, Mode::Auto) => "自动 · 曲线控制".into(),
            (Phase::Ready, Mode::Manual) => format!("手动 · 锁定 {}%", self.slider_value()),
        };

        // 温度串：热区 + 传感器
        let zone_str = if self.snap.zone_c > 0.0 {
            format!("{:.1}°C", self.snap.zone_c)
        } else {
            "—".into()
        };
        let mut sensors: Vec<String> = Vec::new();
        if self.snap.sensor0 > 0 && self.snap.sensor0 < 120 {
            sensors.push(self.snap.sensor0.to_string());
        }
        if self.snap.sensor1 > 0
            && self.snap.sensor1 < 120
            && self.snap.sensor1 != self.snap.sensor0
        {
            sensors.push(self.snap.sensor1.to_string());
        }
        let sensor_str = if sensors.is_empty() {
            "—".into()
        } else {
            format!("{}°C", sensors.join(" / "))
        };

        // ── 1. 顶部大号示数 + 状态胶囊 + 内联温度 ──
        let hero = div()
            .flex()
            .flex_row()
            .items_end()
            .justify_between()
            .w_full()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .line_height(px(15.))
                            .text_color(rgb(MUTED))
                            .child("当前转速"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_end()
                            .gap(px(3.))
                            .child(
                                div()
                                    .font_family(NUM_FONT)
                                    .font_features(tnum.clone())
                                    .text_size(px(50.))
                                    .line_height(px(50.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(INK))
                                    .child(hero_text),
                            )
                            .when(has_duty, |el| {
                                el.child(
                                    div()
                                        .font_family(NUM_FONT)
                                        .text_size(px(19.))
                                        .line_height(px(22.))
                                        .font_weight(FontWeight::NORMAL)
                                        .text_color(rgb(MUTED))
                                        .pb(px(6.))
                                        .child("%"),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap(px(8.))
                    .pb(px(4.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .px(px(10.))
                            .py(px(4.))
                            .rounded_full()
                            .bg(rgb(pal.tint))
                            .border_1()
                            .border_color(rgb(pal.border))
                            .child(div().size(px(6.)).rounded_full().bg(rgb(pal.main)))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .line_height(px(14.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(pal.main))
                                    .child(badge_text),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_baseline()
                            .gap(px(6.))
                            .text_size(px(11.5))
                            .line_height(px(15.))
                            .child(div().text_color(rgb(MUTED)).child("热区"))
                            .child(
                                div()
                                    .font_family(NUM_FONT)
                                    .font_features(tnum.clone())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(INK))
                                    .child(zone_str),
                            )
                            .child(div().text_color(rgb(FAINT)).child("·"))
                            .child(div().text_color(rgb(MUTED)).child("传感"))
                            .child(
                                div()
                                    .font_family(NUM_FONT)
                                    .font_features(tnum.clone())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(INK_SOFT))
                                    .child(sensor_str),
                            ),
                    ),
            );

        // ── 2. 模式切换（自动曲线 / 手动） ──
        let seg_btn = |id: &'static str,
                       label: &'static str,
                       target_mode: Mode,
                       accent: u32,
                       cx: &mut Context<FanApp>| {
            let active = ready && self.snap.mode == target_mode;
            let mut el = div()
                .id(id)
                .flex_1()
                .h(px(30.))
                .rounded(px(7.))
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .text_size(px(12.5))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                });

            if active {
                el = el
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER_STRONG))
                    .text_color(rgb(INK))
                    .shadow_xs()
                    .child(div().size(px(5.5)).rounded_full().bg(rgb(accent)))
                    .child(label);
            } else if ready {
                el = el
                    .text_color(rgb(MUTED))
                    .cursor_pointer()
                    .hover(|s| s.bg(with_alpha(SURFACE, 0x90)).text_color(rgb(INK)))
                    .child(label);
            } else {
                el = el.text_color(rgb(FAINT)).child(label);
            }

            el.on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.send_mode(target_mode, window, cx);
            }))
        };

        let mode_bar = div()
            .w_full()
            .p(px(3.))
            .rounded(px(10.))
            .bg(rgb(WELL))
            .border_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_row()
            .gap(px(3.))
            .child(seg_btn("seg-auto", "自动曲线", Mode::Auto, AUTO_MAIN, cx))
            .child(seg_btn("seg-manual", "手动", Mode::Manual, MANUAL_MAIN, cx));

        // ── 3. 手动转速滑块卡片（仅手动页显示，带 EC 63% 封顶刻度） ──
        let show_slider = self.snap.mode == Mode::Manual;
        let slider_val = self.slider_value();
        let frac = slider_val as f32 / 100.0;
        let cap_frac = EC_LOW_TEMP_CAP as f32 / 100.0;
        let slider_bounds = self.slider_bounds.clone();
        let dragging = self.dragging;
        let is_manual = ready && self.snap.mode == Mode::Manual;
        let track_accent = if ready { MANUAL_MAIN } else { BORDER_STRONG };

        let slider_hint = match (&self.snap.phase, self.snap.mode) {
            (Phase::Ready, Mode::Manual) => "手动锁定中",
            _ => "",
        };

        let slider_card = div()
            .w_full()
            .bg(rgb(SURFACE))
            .rounded_xl()
            .border_1()
            .border_color(rgb(BORDER))
            .px(px(15.))
            .pt(px(12.))
            .pb(px(11.))
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_baseline()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_baseline()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(INK_SOFT))
                                    .child("手动转速"),
                            )
                            .when(!slider_hint.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(px(10.5))
                                        .line_height(px(14.))
                                        .text_color(rgb(if is_manual { MANUAL_MAIN } else { FAINT }))
                                        .child(slider_hint),
                                )
                            }),
                    )
                    .child(
                        div()
                            .font_family(NUM_FONT)
                            .font_features(tnum.clone())
                            .text_size(px(15.))
                            .line_height(px(18.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(if is_manual { MANUAL_MAIN } else { INK }))
                            .child(format!("{slider_val}%")),
                    ),
            )
            .child(
                div()
                    .mt(px(8.))
                    .mx(px(5.))
                    .id("slider")
                    .relative()
                    .h(px(24.))
                    .when(ready, |el| {
                        el.cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, ev: &MouseDownEvent, _window, cx| {
                                    this.dragging = true;
                                    this.drag_to(ev.position.x, cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .on_mouse_move(cx.listener(
                                |this, ev: &MouseMoveEvent, _window, cx| {
                                    if this.dragging {
                                        this.drag_to(ev.position.x, cx);
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, _ev: &MouseUpEvent, _window, cx| {
                                    this.dragging = false;
                                    cx.notify();
                                }),
                            )
                            .on_mouse_up_out(
                                MouseButton::Left,
                                cx.listener(|this, _ev: &MouseUpEvent, _window, cx| {
                                    this.dragging = false;
                                    cx.notify();
                                }),
                            )
                    })
                    .child(
                        canvas(
                            move |bounds, _window, _cx| {
                                slider_bounds.set(Some(bounds));
                            },
                            |_bounds, _state, _window, _cx| {},
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    )
                    // 底轨
                    .child(
                        div()
                            .absolute()
                            .top(px(9.))
                            .left_0()
                            .w_full()
                            .h(px(6.))
                            .rounded_full()
                            .bg(rgb(TRACK)),
                    )
                    // 填充轨
                    .child(
                        div()
                            .absolute()
                            .top(px(9.))
                            .left_0()
                            .w(relative(frac))
                            .h(px(6.))
                            .rounded_full()
                            .bg(rgb(track_accent)),
                    )
                    // EC 约 63% 低温封顶刻度线
                    .child(
                        div()
                            .absolute()
                            .top(px(6.))
                            .left(relative(cap_frac))
                            .ml(px(-0.75))
                            .w(px(1.5))
                            .h(px(12.))
                            .rounded_full()
                            .bg(with_alpha(MANUAL_MAIN, 0x78)),
                    )
                    // 圆形手柄
                    .child(
                        div()
                            .absolute()
                            .top(px(3.))
                            .left(relative(frac))
                            .ml(px(-9.))
                            .size(px(18.))
                            .rounded_full()
                            .bg(rgb(SURFACE))
                            .border_2()
                            .border_color(rgb(if dragging {
                                track_accent
                            } else if is_manual {
                                MANUAL_MAIN
                            } else if ready {
                                BORDER_STRONG
                            } else {
                                BORDER
                            }))
                            .shadow_sm()
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(dragging, |el| {
                                el.child(div().size(px(5.)).rounded_full().bg(rgb(track_accent)))
                            }),
                    ),
            )
            // 刻度标尺（与滑块轨道 0–100% 几何对齐）
            .child(
                div()
                    .mt(px(4.))
                    .mx(px(5.))
                    .relative()
                    .h(px(14.))
                    .font_family(NUM_FONT)
                    .font_features(tnum.clone())
                    .text_size(px(10.))
                    .line_height(px(13.))
                    .text_color(rgb(FAINT))
                    .child(div().absolute().top_0().left_0().child("0"))
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left(relative(0.25))
                            .ml(px(-14.))
                            .w(px(28.))
                            .flex()
                            .justify_center()
                            .child("25"),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left(relative(0.50))
                            .ml(px(-14.))
                            .w(px(28.))
                            .flex()
                            .justify_center()
                            .child("50"),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left(relative(cap_frac))
                            .ml(px(-14.))
                            .w(px(28.))
                            .flex()
                            .justify_center()
                            .text_size(px(9.5))
                            .text_color(with_alpha(MANUAL_MAIN, 0xC0))
                            .child(format!("{EC_LOW_TEMP_CAP}↑")),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left(relative(0.75))
                            .ml(px(-14.))
                            .w(px(28.))
                            .flex()
                            .justify_center()
                            .child("75"),
                    )
                    .child(div().absolute().top_0().right_0().child("100")),
            );

        // ── 4. 双/三风扇独立读数 + 近期趋势线卡片 ──
        let duty_hist = self.snap.duty_history.clone();
        let fan1_hist = self.snap.fan1_history.clone();
        let spark_accent = pal.main;
        let has_spark = duty_hist.len() >= 2;

        let mut fan_rows = div()
            .w(px(126.))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .justify_center()
            .gap(px(if self.snap.three_fan { 6. } else { 10. }))
            .child(fan_meter_row(
                "风扇 1",
                self.snap.shown,
                spark_accent,
                tnum.clone(),
            ))
            .child(fan_meter_row(
                "风扇 2",
                self.snap.fan1,
                FAN2_COLOR,
                tnum.clone(),
            ));
        if self.snap.three_fan {
            fan_rows = fan_rows.child(fan_meter_row(
                "风扇 3",
                self.snap.fan2,
                MUTED,
                tnum.clone(),
            ));
        }

        let fans_card = div()
            .w_full()
            .bg(rgb(SURFACE))
            .rounded_xl()
            .border_1()
            .border_color(rgb(BORDER))
            .px(px(15.))
            .pt(px(11.))
            .pb(px(12.))
            .flex()
            .flex_col()
            .gap(px(9.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(15.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(INK_SOFT))
                            .child(if self.snap.three_fan {
                                "三风扇读数"
                            } else {
                                "双风扇读数"
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .text_size(px(10.5))
                            .line_height(px(13.))
                            .text_color(rgb(FAINT))
                            .child("近 36s 趋势")
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(3.))
                                    .child(div().w(px(8.)).h(px(2.)).rounded_full().bg(rgb(spark_accent)))
                                    .child("F1"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(3.))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .gap(px(1.5))
                                            .child(div().w(px(3.5)).h(px(1.5)).rounded_full().bg(rgb(FAN2_COLOR)))
                                            .child(div().w(px(3.5)).h(px(1.5)).rounded_full().bg(rgb(FAN2_COLOR))),
                                    )
                                    .child("F2"),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_stretch()
                    .gap(px(14.))
                    .w_full()
                    .child(fan_rows)
                    .child(div().w(px(1.)).bg(rgb(GRID_LINE)))
                    .child(
                        div()
                            .flex_1()
                            .h(px(if self.snap.three_fan { 74. } else { 58. }))
                            .relative()
                            .child(
                                canvas(
                                    |_bounds, _window, _cx| {},
                                    move |bounds, _state, window, _cx| {
                                        paint_sparkline(
                                            bounds,
                                            &duty_hist,
                                            &fan1_hist,
                                            spark_accent,
                                            window,
                                        );
                                    },
                                )
                                .size_full(),
                            )
                            .when(!has_spark, |el| {
                                el.child(
                                    div()
                                        .absolute()
                                        .top_0()
                                        .left_0()
                                        .size_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(10.5))
                                        .text_color(rgb(FAINT))
                                        .child("采样中…"),
                                )
                            }),
                    ),
            );

        // ── 5. 实时温控曲线卡片 ──
        let zone_c = self.snap.zone_c;
        let shown = self.snap.shown;
        let mode = self.snap.mode;
        let curve_summary = if zone_c > 0.0 {
            let target = clamp_pct(curve_for(zone_c));
            match mode {
                Mode::Auto => format!("{zone_c:.1}°C → 目标 {target}%"),
                Mode::Manual => format!("{zone_c:.1}°C · 曲线参考 {target}%"),
            }
        } else {
            "等待温度读数".into()
        };

        let curve_card = div()
            .w_full()
            .bg(rgb(SURFACE))
            .rounded_xl()
            .border_1()
            .border_color(rgb(BORDER))
            .px(px(15.))
            .pt(px(11.))
            .pb(px(10.))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_baseline()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(15.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(INK_SOFT))
                            .child("自动温控曲线"),
                    )
                    .child(
                        div()
                            .font_family(NUM_FONT)
                            .font_features(tnum.clone())
                            .text_size(px(11.))
                            .line_height(px(14.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(if mode == Mode::Auto { AUTO_MAIN } else { MUTED }))
                            .child(curve_summary),
                    ),
            )
            // 图表主体：左侧 Y 轴刻度 + 矢量画布
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_stretch()
                    .gap(px(5.))
                    .w_full()
                    .h(px(88.))
                    .child(
                        div()
                            .w(px(22.))
                            .h_full()
                            .py(px(3.))
                            .flex()
                            .flex_col()
                            .justify_between()
                            .items_end()
                            .font_family(NUM_FONT)
                            .font_features(tnum.clone())
                            .text_size(px(9.5))
                            .line_height(px(10.))
                            .text_color(rgb(FAINT))
                            .child("100")
                            .child("50")
                            .child("0"),
                    )
                    .child(
                        div().flex_1().h_full().child(
                            canvas(
                                |_bounds, _window, _cx| {},
                                move |bounds, _state, window, _cx| {
                                    paint_temp_curve(
                                        bounds, zone_c, shown, mode, pal.main, window,
                                    );
                                },
                            )
                            .size_full(),
                        ),
                    ),
            )
            // X 轴温度刻度（精确对齐画布内 pad_l=4 / pad_r=8 的网格坐标）
            .child(
                div()
                    .pl(px(31.))
                    .pr(px(8.))
                    .relative()
                    .h(px(13.))
                    .font_family(NUM_FONT)
                    .font_features(tnum.clone())
                    .text_size(px(9.5))
                    .line_height(px(12.))
                    .text_color(rgb(FAINT))
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .h_full()
                            .child(div().absolute().top_0().left_0().child("40°C"))
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .left(relative(0.25))
                                    .ml(px(-14.))
                                    .w(px(28.))
                                    .flex()
                                    .justify_center()
                                    .child("55°"),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .left(relative(0.50))
                                    .ml(px(-14.))
                                    .w(px(28.))
                                    .flex()
                                    .justify_center()
                                    .child("70°"),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .left(relative(0.75))
                                    .ml(px(-14.))
                                    .w(px(28.))
                                    .flex()
                                    .justify_center()
                                    .child("85°"),
                            )
                            .child(div().absolute().top_0().right_0().child("100°")),
                    ),
            );

        // ── 6. 底部紧凑状态栏 + 设置入口 ──
        let alert: Option<String> = match &self.snap.phase {
            Phase::Failed(msg) => Some(msg.clone()),
            _ if !self.snap.notice.is_empty() => Some(self.snap.notice.clone()),
            _ => None,
        };

        let update_available = matches!(self.update, UpdateState::Available { .. });

        let settings_btn = div()
            .id("btn-settings")
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.))
            .px(px(8.))
            .py(px(3.))
            .rounded(px(6.))
            .text_size(px(11.))
            .line_height(px(14.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(if self.settings_open { INK } else { MUTED }))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(WELL)).text_color(rgb(INK)))
            .when(update_available, |el| {
                el.child(div().size(px(5.)).rounded_full().bg(rgb(AUTO_MAIN)))
            })
            .child(if update_available { "设置 · 新版本" } else { "设置" })
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.settings_open = !this.settings_open;
                if this.settings_open
                    && this.snap.auto_check_update
                    && !this.demo
                    && matches!(this.update, UpdateState::Idle)
                {
                    this.start_update_check(cx);
                } else {
                    cx.notify();
                }
            }));

        let footer_left = if let Some(msg) = alert {
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .px(px(10.))
                .py(px(6.))
                .rounded_lg()
                .bg(rgb(MAX_TINT))
                .border_1()
                .border_color(rgb(MAX_BORDER))
                .child(
                    div()
                        .size(px(6.))
                        .rounded_full()
                        .flex_shrink_0()
                        .bg(rgb(MAX_MAIN)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.))
                        .line_height(px(14.))
                        .text_color(rgb(MAX_MAIN))
                        .truncate()
                        .child(msg),
                )
        } else {
            let hint = match self.snap.mode {
                Mode::Manual => "手动档关闭后仍保持生效 · 63↑ 为 EC 低温封顶参考",
                _ => "自动曲线需保持程序开启 · 63↑ 为 EC 低温封顶参考",
            };
            div()
                .w_full()
                .pt(px(2.))
                .text_size(px(10.5))
                .line_height(px(14.))
                .text_color(rgb(FAINT))
                .truncate()
                .child(hint)
        };

        let footer = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(div().flex_1().min_w_0().child(footer_left))
            .child(settings_btn);

        // ── 7. 设置弹窗（自启动 / 自动检查更新 / 版本信息） ──
        let current_version = env!("CARGO_PKG_VERSION");
        let (status_text, status_color) = match &self.update {
            UpdateState::Idle => ("尚未检查更新".to_string(), MUTED),
            UpdateState::Checking => ("正在检查更新…".to_string(), MUTED),
            UpdateState::Latest => (format!("已是最新版本 v{current_version}"), MUTED),
            UpdateState::Available { version, .. } => (format!("发现新版本 {version}"), AUTO_MAIN),
            UpdateState::Failed(e) => (format!("检查失败：{e}"), MAX_MAIN),
        };
        let action_is_open = matches!(self.update, UpdateState::Available { .. });
        let action_url = match &self.update {
            UpdateState::Available { url, .. } => Some(url.clone()),
            _ => None,
        };
        let action_label = match &self.update {
            UpdateState::Checking => "检查中…",
            UpdateState::Available { .. } => "前往下载",
            UpdateState::Latest => "重新检查",
            UpdateState::Failed(_) => "重试",
            UpdateState::Idle => "检查更新",
        };
        let action_enabled = !matches!(self.update, UpdateState::Checking);

        let autostart_switch = div()
            .id("toggle-autostart")
            .relative()
            .w(px(38.))
            .h(px(22.))
            .flex_shrink_0()
            .rounded_full()
            .bg(rgb(if self.autostart { AUTO_MAIN } else { 0xD5D2CA }))
            .cursor_pointer()
            .child(
                div()
                    .absolute()
                    .top(px(3.))
                    .left(px(if self.autostart { 19. } else { 3. }))
                    .size(px(16.))
                    .rounded_full()
                    .bg(rgb(SURFACE))
                    .shadow_xs(),
            )
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.toggle_autostart(cx);
            }));

        let update_switch = div()
            .id("toggle-auto-update")
            .relative()
            .w(px(38.))
            .h(px(22.))
            .flex_shrink_0()
            .rounded_full()
            .bg(rgb(if self.snap.auto_check_update { AUTO_MAIN } else { 0xD5D2CA }))
            .cursor_pointer()
            .child(
                div()
                    .absolute()
                    .top(px(3.))
                    .left(px(if self.snap.auto_check_update { 19. } else { 3. }))
                    .size(px(16.))
                    .rounded_full()
                    .bg(rgb(SURFACE))
                    .shadow_xs(),
            )
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.toggle_auto_update(cx);
            }));

        let mut action_btn = div()
            .id("btn-update-action")
            .flex_shrink_0()
            .px(px(10.))
            .py(px(5.))
            .rounded(px(6.))
            .text_size(px(11.5))
            .line_height(px(14.))
            .font_weight(FontWeight::MEDIUM)
            .bg(rgb(if action_is_open { AUTO_MAIN } else { SURFACE }))
            .border_1()
            .border_color(rgb(if action_is_open { AUTO_MAIN } else { BORDER_STRONG }))
            .text_color(rgb(if action_is_open { SURFACE } else { INK_SOFT }))
            .child(action_label);
        if action_enabled {
            action_btn = action_btn
                .cursor_pointer()
                .hover(move |s| {
                    if action_is_open {
                        s.bg(rgb(0x174EA6))
                    } else {
                        s.bg(rgb(BG))
                    }
                })
                .active(|s| s.opacity(0.9))
                .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                    if let Some(url) = action_url.clone() {
                        win::open_url(&url);
                        this.settings_open = false;
                    } else {
                        this.start_update_check(cx);
                    }
                    cx.notify();
                }));
        } else {
            action_btn = action_btn.opacity(0.6);
        }

        let autostart_error = self.autostart_error.clone();

        let settings_modal = div()
            .id("settings-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x16161880))
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _window, cx| {
                    this.settings_open = false;
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("settings-card")
                    .w(px(368.))
                    .bg(rgb(SURFACE))
                    .rounded_xl()
                    .border_1()
                    .border_color(rgb(BORDER_STRONG))
                    .shadow_lg()
                    .px(px(18.))
                    .pt(px(15.))
                    .pb(px(16.))
                    .flex()
                    .flex_col()
                    .gap(px(13.))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_this, _: &MouseDownEvent, _window, cx| {
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .line_height(px(19.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(INK))
                                    .child("设置"),
                            )
                            .child(
                                div()
                                    .id("btn-settings-done")
                                    .px(px(9.))
                                    .py(px(3.))
                                    .rounded(px(6.))
                                    .text_size(px(11.5))
                                    .line_height(px(14.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(MUTED))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(WELL)).text_color(rgb(INK)))
                                    .child("完成")
                                    .on_click(cx.listener(
                                        |this, _: &ClickEvent, _window, cx| {
                                            this.settings_open = false;
                                            cx.notify();
                                        },
                                    )),
                            ),
                    )
                    .child(setting_row(
                        "自启动",
                        "登录 Windows 后自动启动",
                        autostart_switch,
                    ))
                    .when_some(autostart_error, |el, err| {
                        el.child(
                            div()
                                .w_full()
                                .text_size(px(10.5))
                                .line_height(px(14.))
                                .text_color(rgb(MAX_MAIN))
                                .child(err),
                        )
                    })
                    .child(div().w_full().h(px(1.)).bg(rgb(GRID_LINE)))
                    .child(setting_row(
                        "自动检查更新",
                        "启动时检查 GitHub 最新版本",
                        update_switch,
                    ))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .px(px(11.))
                            .py(px(10.))
                            .rounded_lg()
                            .bg(rgb(BG))
                            .border_1()
                            .border_color(rgb(BORDER))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .font_family(NUM_FONT)
                                            .font_features(tnum.clone())
                                            .text_size(px(12.))
                                            .line_height(px(15.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(INK))
                                            .child(format!("当前版本 v{current_version}")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .line_height(px(14.))
                                            .text_color(rgb(status_color))
                                            .truncate()
                                            .child(status_text),
                                    ),
                            )
                            .child(action_btn),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .child(
                                div()
                                    .id("btn-quit")
                                    .px(px(8.))
                                    .py(px(3.))
                                    .rounded(px(6.))
                                    .text_size(px(11.))
                                    .line_height(px(14.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(MUTED))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(MAX_TINT)).text_color(rgb(MAX_MAIN)))
                                    .child("退出程序")
                                    .on_click(cx.listener(
                                        |_this, _: &ClickEvent, window, _cx| {
                                            window.remove_window();
                                        },
                                    )),
                            ),
                    ),
            );

        div()
            .size_full()
            .relative()
            .bg(rgb(BG))
            .font_family(CJK_FONT)
            .text_size(px(13.))
            .text_color(rgb(INK))
            .child(
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .justify_between()
                    .px(px(20.))
                    .pt(px(16.))
                    .pb(px(14.))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(11.))
                            .child(hero)
                            .child(mode_bar)
                            .when(show_slider, |el| el.child(slider_card))
                            .child(fans_card)
                            .child(curve_card),
                    )
                    .child(footer),
            )
            .when(self.settings_open, |el| el.child(settings_modal))
    }
}
