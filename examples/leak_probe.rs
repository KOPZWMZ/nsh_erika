//! 无窗口泄漏探针：反复「建引擎 → 播一会儿 → 停 → 销毁」，每次打印
//! **全量线程直方图 + RSS**，用来回答"进出播放页为什么线程数一直涨"。
//!
//! 和 demo 的区别：这里**没有窗口、没有 GTK、没有 erika.video 组件**，
//! 只有 `ErikaPlayer::new()` 和它的所有权票据。所以：
//!
//! - 这里也涨  → 泄漏在引擎/presenter（erika + 驱动），与 NSH 视口无关
//! - 这里不涨  → 泄漏在视口那条路（`erika.video` 的挂载/卸载、帧绑定）
//!
//! ```sh
//! N=6 cargo run --example leak_probe --features escape-hatch
//! TEST_VIDEO=/path/to.mkv HOLD_MS=2000 N=8 cargo run --example leak_probe --features escape-hatch
//! MESA_SHADER_CACHE_DISABLE=true N=6 cargo run --example leak_probe --features escape-hatch
//! ```
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use nsh_erika::{ErikaPlayer, MediaRequest};

#[derive(Clone, PartialEq)]
struct Snap {
    threads: usize,
    rss_kb: u64,
    fds: usize,
    fd_dri: usize,
    names: Vec<(String, usize)>,
}

impl Snap {
    fn now() -> Self {
        let mut names: BTreeMap<String, usize> = BTreeMap::new();
        let mut threads = 0;
        if let Ok(entries) = std::fs::read_dir("/proc/self/task") {
            for entry in entries.flatten() {
                let name = std::fs::read_to_string(entry.path().join("comm"))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                *names.entry(name).or_insert(0) += 1;
                threads += 1;
            }
        }
        let rss_kb = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("VmRSS:"))
                    .and_then(|l| l.split_whitespace().nth(1).map(str::to_string))
            })
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut fds = 0;
        let mut fd_dri = 0;
        if let Ok(entries) = std::fs::read_dir("/proc/self/fd") {
            for entry in entries.flatten() {
                if let Ok(target) = std::fs::read_link(entry.path()) {
                    fds += 1;
                    if target.to_string_lossy().contains("/dev/dri") {
                        fd_dri += 1;
                    }
                }
            }
        }
        Self {
            threads,
            rss_kb,
            fds,
            fd_dri,
            names: names.into_iter().collect(),
        }
    }

    fn count(&self, name: &str) -> usize {
        self.names
            .iter()
            .find(|(each, _)| each == name)
            .map_or(0, |(_, c)| *c)
    }

    fn grew(&self, base: &Snap) -> String {
        let mut out: Vec<String> = self
            .names
            .iter()
            .filter_map(|(name, count)| {
                let delta = count.saturating_sub(base.count(name));
                (delta > 0).then(|| format!("{name} +{delta}"))
            })
            .collect();
        out.sort();
        if out.is_empty() {
            "（无）".to_string()
        } else {
            out.join(" ")
        }
    }

    fn line(&self) -> String {
        format!(
            "线程 {:3} · fd {:3} (dri {}) · RSS {:6.1} MiB",
            self.threads,
            self.fds,
            self.fd_dri,
            self.rss_kb as f64 / 1024.0
        )
    }
}

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let rounds = env_usize("N", 6);
    let hold = env_usize("HOLD_MS", 1200);
    let video = std::env::var("TEST_VIDEO")
        .unwrap_or_else(|_| "examples/player/cache/tiny.mkv".to_string());

    println!("片源 {video}");
    println!("轮次 {rounds}，每轮播放 {}ms", hold);

    let base = Snap::now();
    println!("基线  {}", base.line());

    for round in 1..=rounds {
        // 计时：`new()` 在 Linux 上等同常驻（第一次真建引擎，之后只克隆句柄），
        // 所以第 1 轮和后面几轮的耗时差 ≈ "常驻省下来的建引擎时间"。
        let t_new = Instant::now();
        let player = match ErikaPlayer::new() {
            Ok(player) => player,
            Err(error) => {
                eprintln!("第 {round} 轮：引擎起不来: {error}");
                std::process::exit(1);
            }
        };
        let new_ms = t_new.elapsed().as_secs_f64() * 1000.0;
        let t_open = Instant::now();
        player.open(MediaRequest::new(video.clone()));
        let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;
        player.play();
        std::thread::sleep(Duration::from_millis(hold as u64));
        player.stop();
        std::thread::sleep(Duration::from_millis(200));
        let t_drop = Instant::now();
        drop(player); // 常驻模式下只 drop 句柄；每页模式才会真关机
        let drop_ms = t_drop.elapsed().as_secs_f64() * 1000.0;
        std::thread::sleep(Duration::from_millis(800)); // 等线程退干净再看

        let now = Snap::now();
        println!(
            "第 {round} 轮  计时 new {new_ms:.1}ms · open {open_ms:.1}ms · drop {drop_ms:.1}ms"
        );
        println!(
            "第 {round} 轮  {}  Δ线程 {:+} ΔRSS {:+.1} MiB",
            now.line(),
            now.threads as i64 - base.threads as i64,
            (now.rss_kb as f64 - base.rss_kb as f64) / 1024.0
        );
        println!("        累积 {}", now.grew(&base));
    }

    let end = Snap::now();
    println!("\n结束     {}", end.line());
    println!("相对基线 累积 {}", end.grew(&base));
}
