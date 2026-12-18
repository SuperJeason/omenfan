//! 风扇状态机：在后台线程里跑 WMI 轮询、自动曲线与手动档位的下发。

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::config;
use crate::log;
use crate::wmi::{Com, HpBios};

pub const MIN_DUTY: i32 = 5;
pub const EC_LOW_TEMP_CAP: i32 = 63;
pub const HISTORY_CAP: usize = 36;

/// 自动档温度-转速曲线控制点：(摄氏度, 目标档位%)。
pub const AUTO_CURVE: [(f64, i32); 7] = [
    (45.0, 20),
    (55.0, 25),
    (65.0, 35),
    (75.0, 50),
    (85.0, 70),
    (95.0, 90),
    (100.0, 100),
];
const MANUAL_APPLY_EVERY: Duration = Duration::from_millis(150);
const TICK_EVERY: Duration = Duration::from_millis(1000);
const REASSERT_AFTER: Duration = Duration::from_secs(4);
const MAX_REASSERTS: u32 = 3;
const PERF_MODE_BALANCE: u8 = 48;
const NOTICE_TTL: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Auto,
    Manual,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Phase {
    Starting,
    Ready,
    Failed(String),
}

#[derive(Clone, PartialEq, Debug)]
pub struct Snapshot {
    pub phase: Phase,
    pub mode: Mode,
    /// 主风扇（Fan 1）实际档位（0–100），-1 表示还不知道
    pub shown: i32,
    /// 副风扇（Fan 2）实际档位（0–100），-1 表示还不知道
    pub fan1: i32,
    /// 第三风扇（Fan 3）实际档位（0–100），-1 表示没有或未知
    pub fan2: i32,
    pub three_fan: bool,
    /// 手动档目标
    pub last_manual: i32,
    pub sensor0: i32,
    pub sensor1: i32,
    /// 最高的 ACPI 热区温度（摄氏度），-1 未知
    pub zone_c: f64,
    pub zone_count: usize,
    /// 近期主风扇档位历史（最多 HISTORY_CAP 点，每秒一帧）
    pub duty_history: Vec<u8>,
    /// 近期副风扇档位历史
    pub fan1_history: Vec<u8>,
    /// 近期热区温度历史
    pub temp_history: Vec<f32>,
    pub auto_check_update: bool,
    pub notice: String,
}

impl Snapshot {
    pub fn initial() -> Snapshot {
        Snapshot {
            phase: Phase::Starting,
            mode: Mode::Auto,
            shown: -1,
            fan1: -1,
            fan2: -1,
            three_fan: false,
            last_manual: 40,
            sensor0: -1,
            sensor1: -1,
            zone_c: -1.0,
            zone_count: 0,
            duty_history: Vec::new(),
            fan1_history: Vec::new(),
            temp_history: Vec::new(),
            auto_check_update: true,
            notice: String::new(),
        }
    }

    pub fn ready(&self) -> bool {
        matches!(self.phase, Phase::Ready)
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Command {
    Auto,
    Manual(i32),
    SetAutoCheckUpdate(bool),
    Quit,
}

pub struct EngineHandle {
    pub tx: Sender<Command>,
    pub snapshot: Arc<Mutex<Snapshot>>,
    pub ack: Receiver<()>,
}

pub fn spawn(demo: bool) -> EngineHandle {
    let (tx, rx) = mpsc::channel();
    let saved = if demo { None } else { config::load() };
    let mut initial = Snapshot::initial();
    if let Some(cfg) = saved {
        initial.mode = cfg.mode;
        initial.last_manual = cfg.manual;
        initial.auto_check_update = cfg.auto_check_update;
    }
    let snapshot = Arc::new(Mutex::new(initial));
    let (ack_tx, ack_rx) = mpsc::channel();
    let snap = snapshot.clone();
    let _ = thread::Builder::new()
        .name("omenfan-engine".into())
        .spawn(move || {
            let mut worker = Worker::new(snap, saved);
            if demo {
                worker.run_demo(rx);
            } else {
                worker.run_real(rx);
            }
            let _ = ack_tx.send(());
        });
    EngineHandle {
        tx,
        snapshot,
        ack: ack_rx,
    }
}

pub fn clamp_pct(v: i32) -> i32 {
    v.clamp(MIN_DUTY, 100)
}

/// 自动档曲线：45 °C→20%，55→25，65→35，75→50，85→70，95→90，100→100，中间线性插值。
pub fn curve_for(celsius: f64) -> i32 {
    if celsius <= AUTO_CURVE[0].0 {
        return AUTO_CURVE[0].1;
    }
    for i in 1..AUTO_CURVE.len() {
        if celsius <= AUTO_CURVE[i].0 {
            let (t0, v0) = AUTO_CURVE[i - 1];
            let (t1, v1) = AUTO_CURVE[i];
            return (v0 as f64 + (v1 - v0) as f64 * (celsius - t0) / (t1 - t0)).round() as i32;
        }
    }
    100
}

fn push_bounded<T>(buf: &mut Vec<T>, item: T, cap: usize) {
    if buf.len() >= cap {
        let drop_n = buf.len() - cap + 1;
        buf.drain(0..drop_n);
    }
    buf.push(item);
}

struct Worker {
    snap: Arc<Mutex<Snapshot>>,
    bios: Option<HpBios>,
    phase: Phase,
    mode: Mode,
    shown: i32,
    fan1: i32,
    fan2: i32,
    three_fan: bool,
    last_manual: i32,
    sensor0: i32,
    sensor1: i32,
    zone_c: f64,
    zone_count: usize,
    duty_history: Vec<u8>,
    fan1_history: Vec<u8>,
    temp_history: Vec<f32>,
    auto_check_update: bool,
    software_owned: bool,
    last_seen: i32,
    reasserts: u32,
    last_move: Instant,
    pending_write: Option<i32>,
    restore_manual: Option<i32>,
    notice: String,
    notice_until: Instant,
}

impl Worker {
    fn new(snap: Arc<Mutex<Snapshot>>, saved: Option<config::SavedConfig>) -> Worker {
        let past = Instant::now() - Duration::from_secs(1);
        let (mode, last_manual, restore_manual, auto_check_update) = match saved {
            Some(cfg) if cfg.mode == Mode::Manual => {
                (Mode::Manual, cfg.manual, Some(cfg.manual), cfg.auto_check_update)
            }
            Some(cfg) => (cfg.mode, cfg.manual, None, cfg.auto_check_update),
            None => (Mode::Auto, 40, None, true),
        };
        Worker {
            snap,
            bios: None,
            phase: Phase::Starting,
            mode,
            shown: -1,
            fan1: -1,
            fan2: -1,
            three_fan: false,
            last_manual,
            sensor0: -1,
            sensor1: -1,
            zone_c: -1.0,
            zone_count: 0,
            duty_history: Vec::with_capacity(HISTORY_CAP),
            fan1_history: Vec::with_capacity(HISTORY_CAP),
            temp_history: Vec::with_capacity(HISTORY_CAP),
            auto_check_update,
            software_owned: false,
            last_seen: -1,
            reasserts: 0,
            last_move: past,
            pending_write: None,
            restore_manual,
            notice: String::new(),
            notice_until: past,
        }
    }

    fn set_notice(&mut self, msg: String) {
        log::line(&format!("错误：{msg}"));
        self.notice = msg;
        self.notice_until = Instant::now() + NOTICE_TTL;
    }

    fn publish(&self) {
        let snapshot = Snapshot {
            phase: self.phase.clone(),
            mode: self.mode,
            shown: self.shown,
            fan1: self.fan1,
            fan2: self.fan2,
            three_fan: self.three_fan,
            last_manual: self.last_manual,
            sensor0: self.sensor0,
            sensor1: self.sensor1,
            zone_c: self.zone_c,
            zone_count: self.zone_count,
            duty_history: self.duty_history.clone(),
            fan1_history: self.fan1_history.clone(),
            temp_history: self.temp_history.clone(),
            auto_check_update: self.auto_check_update,
            notice: if Instant::now() < self.notice_until {
                self.notice.clone()
            } else {
                String::new()
            },
        };
        if let Ok(mut guard) = self.snap.lock() {
            if *guard != snapshot {
                *guard = snapshot;
            }
        }
    }

    // ───────────────────────── 真实 WMI 模式 ─────────────────────────

    fn run_real(&mut self, rx: Receiver<Command>) {
        let _com = match Com::init() {
            Ok(com) => com,
            Err(e) => {
                log::line(&format!("COM 初始化失败：{e}"));
                self.phase = Phase::Failed("初始化 COM 失败".into());
                self.publish();
                return;
            }
        };
        match HpBios::open() {
            Ok(bios) => {
                log::line(&format!(
                    "接口 {} 就绪；三风扇={}",
                    bios.iface(),
                    bios.three_fan()
                ));
                self.three_fan = bios.three_fan();
                self.bios = Some(bios);
                self.phase = Phase::Ready;
                if let Some(pct) = self.restore_manual.take() {
                    self.take_control();
                    self.pending_write = Some(pct);
                    log::line(&format!("恢复手动档 {pct}%"));
                }
            }
            Err(e) => {
                log::line(&format!("未就绪：{}", e.message()));
                self.phase = Phase::Failed(e.message());
            }
        }
        self.publish();
        self.loop_real(rx);
    }

    fn loop_real(&mut self, rx: Receiver<Command>) {
        let mut next_tick = Instant::now() + Duration::from_millis(50);
        let mut last_apply = Instant::now() - MANUAL_APPLY_EVERY;

        loop {
            let now = Instant::now();
            let apply_due = last_apply + MANUAL_APPLY_EVERY;
            let deadline = if self.pending_write.is_some() {
                apply_due.min(next_tick)
            } else {
                next_tick
            };
            let timeout = deadline
                .saturating_duration_since(now)
                .max(Duration::from_millis(1));

            let mut quit = false;
            match rx.recv_timeout(timeout) {
                Ok(cmd) => quit = self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => quit = true,
            }
            while !quit {
                match rx.try_recv() {
                    Ok(cmd) => quit = self.handle(cmd),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        quit = true;
                        break;
                    }
                }
            }
            if quit {
                break;
            }

            let now = Instant::now();
            if let Some(pct) = self.pending_write {
                if now.duration_since(last_apply) >= MANUAL_APPLY_EVERY {
                    let res = match &self.bios {
                        Some(bios) => bios.set_duty(pct, pct),
                        None => Ok(()),
                    };
                    if let Err(e) = res {
                        self.set_notice(e.message());
                    }
                    self.pending_write = None;
                    last_apply = Instant::now();
                }
            }
            if now >= next_tick {
                self.tick();
                next_tick = Instant::now() + TICK_EVERY;
            }
            self.publish();
        }

        // 退出不再改写档位：手动档保留用户设定，自动档保留当前档位（EC 不会自己回 BIOS 曲线）
        if self.mode == Mode::Manual {
            if let Some(bios) = &self.bios {
                let pct = clamp_pct(self.last_manual);
                match bios.set_duty(pct, pct) {
                    Ok(()) => log::line(&format!("退出：保留手动档 {pct}%")),
                    Err(e) => log::line(&format!("退出收尾失败：{}", e.message())),
                }
            }
        } else if self.shown >= 0 {
            log::line(&format!("退出：保留当前档位 {}%", self.shown));
        } else {
            log::line("引擎退出");
        }
        config::save(self.mode, self.last_manual, self.auto_check_update);
        self.publish();
    }

    fn handle(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::Quit => true,

            Command::Auto => {
                if self.mode != Mode::Auto {
                    log::line("模式 -> 自动");
                }
                let res = match &self.bios {
                    Some(bios) => bios
                        .set_max_fan(false)
                        .and_then(|_| bios.call(0x1A, &[0xFF, PERF_MODE_BALANCE], 0)),
                    None => return false,
                };
                match res {
                    Ok(_) => {
                        self.software_owned = true;
                    }
                    Err(e) => {
                        self.software_owned = false;
                        self.set_notice(e.message());
                    }
                }
                self.mode = Mode::Auto;
                self.pending_write = None;
                config::save(self.mode, self.last_manual, self.auto_check_update);
                false
            }

            Command::Manual(pct) => {
                if self.bios.is_none() {
                    return false;
                }
                let pct = clamp_pct(pct);
                if self.mode != Mode::Manual {
                    log::line(&format!("模式 -> 手动 {pct}%"));
                }
                self.mode = Mode::Manual;
                self.last_manual = pct;
                self.last_seen = -1;
                self.last_move = Instant::now();
                self.reasserts = 0;
                if !self.software_owned {
                    self.take_control();
                }
                self.pending_write = Some(pct);
                config::save(self.mode, self.last_manual, self.auto_check_update);
                false
            }

            Command::SetAutoCheckUpdate(enabled) => {
                self.auto_check_update = enabled;
                config::save(self.mode, self.last_manual, self.auto_check_update);
                false
            }
        }
    }

    fn take_control(&mut self) {
        if self.software_owned {
            return;
        }
        let res = match &self.bios {
            Some(bios) => bios.call(0x1A, &[0xFF, PERF_MODE_BALANCE], 0),
            None => return,
        };
        match res {
            Ok(_) => {
                self.software_owned = true;
                log::line("接管风扇（0x1A 模式 48）");
            }
            Err(e) => self.set_notice(e.message()),
        }
    }

    fn tick(&mut self) {
        let (duty, s0, s1, zones) = match &self.bios {
            Some(bios) => (
                bios.read_duty(),
                bios.read_sensor(0),
                bios.read_sensor(1),
                bios.thermal_zones(),
            ),
            None => return,
        };

        // 刷新读数
        if let Some((d0, d1, d2)) = duty {
            self.shown = d0;
            self.fan1 = d1;
            self.fan2 = d2;
            if d0 >= 0 {
                push_bounded(&mut self.duty_history, d0.clamp(0, 100) as u8, HISTORY_CAP);
            }
            if d1 >= 0 {
                push_bounded(&mut self.fan1_history, d1.clamp(0, 100) as u8, HISTORY_CAP);
            }
        }
        self.sensor0 = s0;
        self.sensor1 = s1;
        self.zone_count = zones.len();
        self.zone_c = if zones.is_empty() {
            -1.0
        } else {
            zones.iter().cloned().fold(f64::MIN, f64::max)
        };
        if self.zone_c > 0.0 {
            push_bounded(&mut self.temp_history, self.zone_c as f32, HISTORY_CAP);
        }

        match self.mode {
            Mode::Auto => {
                if self.zone_c > 0.0 {
                    let want = clamp_pct(curve_for(self.zone_c));
                    if self.shown < 0 || (self.shown - want).abs() > 3 {
                        // 0x2E 之前必须先 0x1A 接管，否则 EC 会忽略
                        if !self.software_owned {
                            self.take_control();
                        }
                        let res = self.bios.as_ref().map(|b| b.set_duty(want, want));
                        if let Some(Err(e)) = res {
                            self.set_notice(e.message());
                        }
                    }
                }
            }
            Mode::Manual => {
                if self.shown >= 0 {
                    if self.shown != self.last_seen {
                        self.last_seen = self.shown;
                        self.last_move = Instant::now();
                    } else if self.last_move.elapsed() >= REASSERT_AFTER
                        && (self.shown - self.last_manual).abs() > 3
                        && self.reasserts < MAX_REASSERTS
                    {
                        self.reasserts += 1;
                        log::line(&format!(
                            "卡在 {}%，重新接管并重发 {}%（第 {} 次）",
                            self.shown, self.last_manual, self.reasserts
                        ));
                        self.software_owned = false;
                        self.take_control();
                        let pct = self.last_manual;
                        let res = self.bios.as_ref().map(|b| b.set_duty(pct, pct));
                        if let Some(Err(e)) = res {
                            self.set_notice(e.message());
                        }
                        self.last_move = Instant::now();
                    }
                }
            }
        }
    }

    // ───────────────────────── 演示模式（不碰 WMI） ─────────────────────────

    fn run_demo(&mut self, rx: Receiver<Command>) {
        self.phase = Phase::Ready;
        self.three_fan = false;
        self.sensor0 = 35;
        self.sensor1 = 37;
        self.zone_count = 2;
        self.last_manual = 50;

        // 预置 24 秒真实感波动历史，开窗即可看到趋势线
        const SEED_TEMPS: [f64; 24] = [
            55.8, 56.4, 57.1, 58.0, 59.2, 60.5, 62.1, 63.8, 65.4, 66.8, 68.1, 69.0, 68.4, 67.2,
            66.1, 65.5, 66.3, 67.6, 68.9, 69.8, 69.2, 68.4, 67.5, 66.8,
        ];
        for (i, &t) in SEED_TEMPS.iter().enumerate() {
            let d0 = clamp_pct(curve_for(t));
            let d1 = (d0 - if i % 3 == 0 { 1 } else { 2 }).max(MIN_DUTY);
            push_bounded(&mut self.temp_history, t as f32, HISTORY_CAP);
            push_bounded(&mut self.duty_history, d0 as u8, HISTORY_CAP);
            push_bounded(&mut self.fan1_history, d1 as u8, HISTORY_CAP);
        }
        self.zone_c = *SEED_TEMPS.last().unwrap_or(&66.8);
        self.shown = *self.duty_history.last().unwrap_or(&38) as i32;
        self.fan1 = *self.fan1_history.last().unwrap_or(&36) as i32;
        self.fan2 = -1;
        self.publish();

        let mut step: u64 = 0;
        let mut next_tick = Instant::now() + TICK_EVERY;

        loop {
            let timeout = next_tick
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(120))
                .max(Duration::from_millis(1));
            match rx.recv_timeout(timeout) {
                Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(Command::Auto) => {
                    self.mode = Mode::Auto;
                    let d = clamp_pct(curve_for(self.zone_c.max(1.0)));
                    self.shown = d;
                    self.fan1 = (d - 2).max(MIN_DUTY);
                    push_bounded(&mut self.duty_history, self.shown as u8, HISTORY_CAP);
                    push_bounded(&mut self.fan1_history, self.fan1 as u8, HISTORY_CAP);
                    self.publish();
                }
                Ok(Command::Manual(p)) => {
                    self.mode = Mode::Manual;
                    self.last_manual = clamp_pct(p);
                    self.shown = self.last_manual;
                    self.fan1 = (self.last_manual - 1).max(MIN_DUTY);
                    push_bounded(&mut self.duty_history, self.shown as u8, HISTORY_CAP);
                    push_bounded(&mut self.fan1_history, self.fan1 as u8, HISTORY_CAP);
                    self.publish();
                }
                Ok(Command::SetAutoCheckUpdate(enabled)) => {
                    self.auto_check_update = enabled;
                    self.publish();
                }
                Err(RecvTimeoutError::Timeout) => {}
            }

            if Instant::now() >= next_tick {
                next_tick = Instant::now() + TICK_EVERY;
                step = step.wrapping_add(1);
                let wave = ((step as f64) * 0.35).sin() * 2.2 + ((step as f64) * 0.13).cos() * 1.1;
                self.zone_c = (66.8 + wave).clamp(48.0, 92.0);
                self.sensor0 = 35 + ((step % 5 == 0) as i32);
                self.sensor1 = 37 + ((step % 7 == 0) as i32);
                match self.mode {
                    Mode::Auto => {
                        let d = clamp_pct(curve_for(self.zone_c));
                        self.shown = d;
                        self.fan1 = (d - 2).max(MIN_DUTY);
                    }
                    Mode::Manual => {
                        self.shown = self.last_manual;
                        self.fan1 = (self.last_manual - 1).max(MIN_DUTY);
                    }
                }
                push_bounded(&mut self.temp_history, self.zone_c as f32, HISTORY_CAP);
                push_bounded(&mut self.duty_history, self.shown as u8, HISTORY_CAP);
                push_bounded(&mut self.fan1_history, self.fan1 as u8, HISTORY_CAP);
                self.publish();
            }
        }
    }
}
