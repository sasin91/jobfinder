//! A game by what it does rather than by its name: a program keeps the graphics card's 3D engine
//! busy, in front or behind the window the user switched to.
//!
//! - On Windows, PDH counts each process's share of each engine (the "GPU Engine" counters Task
//!   Manager's GPU column shows), named like
//!   `pid_1234_luid_0x0000_0x0000D8A4_phys_0_eng_0_engtype_3D`; `windows::GpuWatch` reads them.
//! - On Linux, DRM drivers (`amdgpu`, `i915`, `xe`, `nouveau`, `panfrost`, `msm`, `v3d`) report
//!   each open DRM client's cumulative engine time in `/proc/<pid>/fdinfo/<fd>` (`drm-engine-gfx`,
//!   `drm-engine-render`, `drm-engine-3d`, `drm-engine-gpu`, or Intel `xe` `drm-cycles-rcs`);
//!   `linux::GpuWatch` reads them and computes each process's share since the previous look.
//!
//! Blender or a video editor counts too, which is as it should be: they need the card as much.

#[cfg(any(target_os = "linux", test))]
use std::collections::HashMap;
#[cfg(any(target_os = "linux", test))]
use std::time::Duration;

use super::Playing;

/// The share of the 3D engine a program keeps busy, averaged since the last look, from
/// which it counts as a game (a quarter): a browser, a video or the desktop stays well under,
/// any game well over.
pub const GAME_SHARE: f64 = 25.0;

/// The process ID of a 3D engine's counter instance, or None for another engine's.
#[cfg(any(windows, test))]
pub fn three_d_process(instance: &str) -> Option<u32> {
    if !instance.to_ascii_lowercase().ends_with("engtype_3d") {
        return None;
    }
    instance.strip_prefix("pid_")?.split('_').next()?.parse().ok()
}

/// Programs that keep the 3D engine busy without being games, by file name: desktop compositors,
/// and the model servers this app or the user runs (whose load is the very work that should make
/// way).
const NOT_GAMES: &[&str] = &[
    // Windows desktop compositor and local model servers
    "dwm.exe",
    "llama-server.exe",
    "ollama.exe",
    "ollama_llama_server.exe",
    "ollama app.exe",
    "lm studio.exe",
    // Linux local model servers
    "llama-server",
    "ollama",
    "ollama_llama_server",
    "lm-studio",
    // Linux Wayland/X11 desktop compositors and shells
    "hyprland",
    "kwin_wayland",
    "kwin_x11",
    "gnome-shell",
    "mutter",
    "sway",
    "xorg",
    "xwayland",
    "niri",
    "river",
    "labwc",
    "wayfire",
    "weston",
    "plasmashell",
    "quickshell",
];

/// Whether program (its file's name) is a known desktop compositor or model server, not a game.
pub fn is_not_game(program: &str) -> bool {
    NOT_GAMES.iter().any(|name| name.eq_ignore_ascii_case(program))
}

/// Each process's share of the 3D engine, adding its counter instances up (one per adapter
/// and engine), from (instance, share) pairs, the busiest first.
#[cfg(any(windows, test))]
pub fn busiest_processes<'a>(shares: impl IntoIterator<Item = (&'a str, f64)>) -> Vec<(u32, f64)> {
    let mut per_process: Vec<(u32, f64)> = Vec::new();
    for (instance, share) in shares {
        let Some(process_id) = three_d_process(instance) else {
            continue;
        };
        match per_process.iter_mut().find(|(id, _)| *id == process_id) {
            Some((_, total)) => *total += share,
            None => per_process.push((process_id, share)),
        }
    }
    per_process.sort_by(|a, b| b.1.total_cmp(&a.1));
    per_process
}

/// program (its file's name) as a game, when its share is GAME_SHARE or more and it isn't one of
/// NOT_GAMES.
pub fn heavy_app(program: &str, share: f64) -> Option<Playing> {
    (share >= GAME_SHARE && !is_not_game(program)).then(|| Playing::GpuHeavy {
        program: program.to_string(),
        // Whole percents are enough for the log.
        share: share.round() as u32,
    })
}

/// DRM engine names that represent 3D/graphics rendering across Linux drivers:
/// `gfx` (amdgpu), `render` (i915/msm/panthor), `3d` (nouveau/v3d/etnaviv), `gpu` (panfrost/lima).
/// `compute` (used by llama-server), `dec`, `enc`, `copy`, `dma` and `video` are excluded.
#[cfg(any(target_os = "linux", test))]
const LINUX_THREE_D_ENGINES: [&str; 4] = ["gfx", "render", "3d", "gpu"];

/// Identifies one open DRM client on one adapter, so duplicated fds in a process (or inherited
/// across fork) are counted once.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DrmClientKey {
    pub device: String,
    pub client_id: String,
}

/// One DRM client's cumulative 3D usage at a point in time, parsed from `/proc/<pid>/fdinfo/<fd>`.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrmClientSample {
    pub pid: u32,
    /// Cumulative 3D engine execution time in nanoseconds, divided by engine capacity if > 1.
    pub busy_ns: u64,
    /// Intel `xe` render engine cycle counters (`drm-cycles-rcs`, `drm-total-cycles-rcs`).
    pub rcs_cycles: Option<(u64, u64)>,
}

/// Parses one `/proc/<pid>/fdinfo/<fd>` file into a DRM client key and 3D usage sample, or None
/// if the file isn't a DRM fdinfo with 3D engine statistics.
#[cfg(any(target_os = "linux", test))]
pub fn parse_drm_fdinfo(pid: u32, text: &str) -> Option<(DrmClientKey, DrmClientSample)> {
    let mut driver: Option<&str> = None;
    let mut pdev: Option<&str> = None;
    let mut client_id: Option<&str> = None;
    let mut engine_ns: Vec<(&str, u64)> = Vec::new();
    let mut capacities: Vec<(&str, u64)> = Vec::new();
    let mut rcs_cycles: Option<u64> = None;
    let mut rcs_total_cycles: Option<u64> = None;

    for line in text.lines() {
        let Some((key, raw_value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = raw_value.trim();
        if key == "drm-driver" {
            driver = Some(value);
        } else if key == "drm-pdev" {
            pdev = Some(value);
        } else if key == "drm-client-id" {
            client_id = Some(value);
        } else if let Some(engine) = key.strip_prefix("drm-engine-capacity-") {
            if let Ok(cap) = value.parse::<u64>()
                && cap > 0
            {
                capacities.push((engine, cap));
            }
        } else if let Some(engine) = key.strip_prefix("drm-engine-") {
            if LINUX_THREE_D_ENGINES.contains(&engine)
                && let Some(ns) = parse_duration_ns(value)
            {
                engine_ns.push((engine, ns));
            }
        } else if key == "drm-cycles-rcs" {
            rcs_cycles = value.parse().ok();
        } else if key == "drm-total-cycles-rcs" {
            rcs_total_cycles = value.parse().ok();
        }
    }

    let client_id = client_id?;
    let device = pdev.or(driver)?;
    let rcs = rcs_cycles.zip(rcs_total_cycles);
    if engine_ns.is_empty() && rcs.is_none() {
        return None;
    }

    let busy_ns = engine_ns.into_iter().fold(0u64, |acc, (engine, ns)| {
        let cap = capacities
            .iter()
            .find(|(name, _)| *name == engine)
            .map_or(1, |(_, cap)| *cap);
        acc.saturating_add(ns / cap)
    });

    Some((
        DrmClientKey {
            device: device.to_string(),
            client_id: client_id.to_string(),
        },
        DrmClientSample {
            pid,
            busy_ns,
            rcs_cycles: rcs,
        },
    ))
}

/// Parses a DRM fdinfo time value (`"415627476 ns"`, `"120 us"`, `"5 ms"`, `"1 s"`) into ns.
#[cfg(any(target_os = "linux", test))]
fn parse_duration_ns(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let amount: u64 = parts.next()?.parse().ok()?;
    let multiplier = match parts.next().unwrap_or("ns") {
        "ns" => 1,
        "us" => 1_000,
        "ms" => 1_000_000,
        "s" => 1_000_000_000,
        _ => return None,
    };
    amount.checked_mul(multiplier)
}

/// Each Linux process's 3D GPU share (percent) between two DRM fdinfo snapshots, busiest first.
#[cfg(any(target_os = "linux", test))]
pub fn busiest_drm_processes(
    previous: &HashMap<DrmClientKey, DrmClientSample>,
    current: &HashMap<DrmClientKey, DrmClientSample>,
    elapsed: Duration,
) -> Vec<(u32, f64)> {
    let elapsed_ns = elapsed.as_nanos() as f64;
    if elapsed_ns <= 0.0 {
        return Vec::new();
    }
    let mut per_process: HashMap<u32, f64> = HashMap::new();
    for (key, cur) in current {
        let Some(prev) = previous.get(key) else {
            continue;
        };
        if prev.pid != cur.pid {
            continue;
        }
        let share = if let (Some((c1, t1)), Some((c0, t0))) = (cur.rcs_cycles, prev.rcs_cycles) {
            if c1 >= c0 && t1 > t0 {
                ((c1 - c0) as f64 / (t1 - t0) as f64) * 100.0
            } else {
                0.0
            }
        } else if cur.busy_ns >= prev.busy_ns {
            ((cur.busy_ns - prev.busy_ns) as f64 / elapsed_ns) * 100.0
        } else {
            0.0
        };
        let clamped = share.clamp(0.0, 100.0);
        if clamped > 0.0 {
            *per_process.entry(cur.pid).or_insert(0.0) += clamped;
        }
    }
    let mut ranked: Vec<(u32, f64)> = per_process.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROBLOX_3D: &str = "pid_4242_luid_0x00000000_0x0000D8A4_phys_0_eng_0_engtype_3D";
    const ROBLOX_COPY: &str = "pid_4242_luid_0x00000000_0x0000D8A4_phys_0_eng_2_engtype_Copy";
    const BROWSER_3D: &str = "pid_77_luid_0x00000000_0x0000D8A4_phys_0_eng_0_engtype_3D";

    const AMDGPU_FDINFO: &str = "\
pos:\t0
drm-driver:\tamdgpu
drm-client-id:\t509
drm-pdev:\t0000:03:00.0
drm-engine-gfx:\t261347529 ns
drm-engine-compute:\t28939758441 ns
";

    const XE_FDINFO: &str = "\
drm-driver:\txe
drm-client-id:\t12
drm-pdev:\t0000:00:02.0
drm-cycles-rcs:\t500000
drm-total-cycles-rcs:\t1000000
";

    #[test]
    fn only_3d_engines_name_their_process() {
        assert_eq!(three_d_process(ROBLOX_3D), Some(4242));
        assert_eq!(three_d_process(ROBLOX_COPY), None);
        assert_eq!(three_d_process("_Total"), None);
    }

    #[test]
    fn a_process_share_adds_up_its_3d_engines_only_busiest_first() {
        let shares = [
            (BROWSER_3D, 10.0),
            (ROBLOX_3D, 30.0),
            (ROBLOX_COPY, 50.0),
            (ROBLOX_3D, 12.5),
            ("_Total", 90.0),
        ];
        assert_eq!(busiest_processes(shares), vec![(4242, 42.5), (77, 10.0)]);
    }

    #[test]
    fn the_desktop_and_model_servers_are_no_games() {
        assert_eq!(heavy_app("dwm.exe", 80.0), None);
        assert_eq!(heavy_app("LLAMA-SERVER.EXE", 95.0), None);
        assert_eq!(heavy_app("ollama_llama_server.exe", 95.0), None);
        assert_eq!(heavy_app("llama-server", 95.0), None);
        assert_eq!(heavy_app("Hyprland", 60.0), None);
        assert_eq!(heavy_app("kwin_wayland", 50.0), None);
    }

    #[test]
    fn a_quarter_of_the_card_makes_a_game() {
        let roblox = heavy_app("RobloxPlayerBeta.exe", 61.6);
        assert_eq!(
            roblox,
            Some(Playing::GpuHeavy {
                program: "RobloxPlayerBeta.exe".to_string(),
                share: 62
            })
        );
        assert_eq!(heavy_app("msedge.exe", 8.0), None);
    }

    #[test]
    fn drm_fdinfo_reads_3d_engines_and_ignores_compute() {
        let (key, sample) = parse_drm_fdinfo(240_694, AMDGPU_FDINFO).unwrap();
        assert_eq!(
            key,
            DrmClientKey {
                device: "0000:03:00.0".to_string(),
                client_id: "509".to_string(),
            }
        );
        assert_eq!(sample.pid, 240_694);
        assert_eq!(sample.busy_ns, 261_347_529);
        assert_eq!(sample.rcs_cycles, None);

        // Compute-only fdinfo has no 3D engine and is ignored.
        let compute_only = "drm-driver:\tamdgpu\ndrm-client-id:\t9\ndrm-engine-compute:\t999 ns\n";
        assert_eq!(parse_drm_fdinfo(10, compute_only), None);
    }

    #[test]
    fn drm_fdinfo_respects_engine_capacity_and_xe_cycles() {
        let multi = "\
drm-driver:\ti915
drm-client-id:\t7
drm-pdev:\t0000:00:02.0
drm-engine-render:\t4000 ms
drm-engine-capacity-render:\t2
";
        let (_, sample) = parse_drm_fdinfo(42, multi).unwrap();
        assert_eq!(sample.busy_ns, 2_000_000_000);

        let (_, xe) = parse_drm_fdinfo(43, XE_FDINFO).unwrap();
        assert_eq!(xe.rcs_cycles, Some((500_000, 1_000_000)));
    }

    #[test]
    fn busiest_drm_processes_computes_share_from_two_samples() {
        let key_game = DrmClientKey {
            device: "0000:03:00.0".to_string(),
            client_id: "100".to_string(),
        };
        let key_browser = DrmClientKey {
            device: "0000:03:00.0".to_string(),
            client_id: "101".to_string(),
        };
        let key_xe = DrmClientKey {
            device: "0000:00:02.0".to_string(),
            client_id: "12".to_string(),
        };
        let previous = HashMap::from([
            (
                key_game.clone(),
                DrmClientSample {
                    pid: 1000,
                    busy_ns: 1_000_000_000,
                    rcs_cycles: None,
                },
            ),
            (
                key_browser.clone(),
                DrmClientSample {
                    pid: 2000,
                    busy_ns: 500_000_000,
                    rcs_cycles: None,
                },
            ),
            (
                key_xe.clone(),
                DrmClientSample {
                    pid: 3000,
                    busy_ns: 0,
                    rcs_cycles: Some((100, 1000)),
                },
            ),
        ]);
        let current = HashMap::from([
            (
                key_game,
                DrmClientSample {
                    pid: 1000,
                    busy_ns: 8_000_000_000,
                    rcs_cycles: None,
                },
            ),
            (
                key_browser,
                DrmClientSample {
                    pid: 2000,
                    busy_ns: 1_000_000_000,
                    rcs_cycles: None,
                },
            ),
            (
                key_xe,
                DrmClientSample {
                    pid: 3000,
                    busy_ns: 0,
                    rcs_cycles: Some((450, 2000)),
                },
            ),
        ]);
        let ranked = busiest_drm_processes(&previous, &current, Duration::from_secs(10));
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].0, 1000);
        assert!((ranked[0].1 - 70.0).abs() < 0.01);
        assert_eq!(ranked[1].0, 3000);
        assert!((ranked[1].1 - 35.0).abs() < 0.01);
        assert_eq!(ranked[2].0, 2000);
        assert!((ranked[2].1 - 5.0).abs() < 0.01);
    }
}
