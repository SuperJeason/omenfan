//! 命令行自检：omenfan.exe --probe [--auto|--max|--set N]
//! 不弹界面，只把 WMI 侧的结果打到 stdout（重定向有效）。

use crate::engine::{clamp_pct, curve_for};
use crate::win::is_admin;
use crate::wmi::{Com, HpBios};

pub fn run(args: &[String]) -> i32 {
    println!("omenfan probe");
    println!("admin={}", is_admin());

    let _com = match Com::init() {
        Ok(c) => c,
        Err(e) => {
            println!("com: {e}");
            return 2;
        }
    };

    if args.iter().any(|a| a == "--diag") {
        for line in crate::wmi::diag() {
            println!("{line}");
        }
        return 0;
    }

    let bios = match HpBios::open() {
        Ok(b) => b,
        Err(e) => {
            println!("open: {:?}", e);
            println!("message: {}", e.message());
            return 1;
        }
    };

    println!(
        "interface={} three_fan={}",
        bios.iface(),
        bios.three_fan()
    );

    if let Some(d) = bios.read_duty() {
        println!("duty={}/{}/{}", d.0, d.1, d.2);
    } else {
        println!("duty=<failed>");
    }
    println!(
        "sensors={}/{}",
        bios.read_sensor(0),
        bios.read_sensor(1)
    );
    let zones = bios.thermal_zones();
    if zones.is_empty() {
        println!("zones=<none>");
    } else {
        let list: Vec<String> = zones.iter().map(|c| format!("{c:.2}")).collect();
        let max = zones.iter().cloned().fold(f64::MIN, f64::max);
        println!("zones={} max={max:.2} curve={}", list.join(","), curve_for(max));
    }

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--auto" => {
                println!("action auto: {:?}", bios.set_max_fan(false).and_then(|_| bios.call(0x1A, &[0xFF, 48], 0)));
            }
            "--max" => {
                println!("action max: {:?}", bios.set_max_fan(true));
            }
            "--set" => {
                if let Some(v) = args.get(i + 1).and_then(|s| s.parse::<i32>().ok()) {
                    let pct = clamp_pct(v);
                    // 和界面一致：0x2E 之前必须先 0x1A 接管
                    println!("action take_control: {:?}", bios.call(0x1A, &[0xFF, 48], 0));
                    println!("action set {pct}: {:?}", bios.set_duty(pct, pct));
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }

    0
}
