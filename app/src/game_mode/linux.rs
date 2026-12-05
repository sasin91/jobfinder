//! Linux's signals: Steam's registry.vdf, Feral's gamemode on the session D-Bus, games installed
//! by native Epic Games Launcher v2 or Heroic/Legendary, gaming wrappers/overlays (gamescope,
//! Lutris's lutris-wrapper, MangoHud), and per-process 3D GPU usage via DRM fdinfo.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use zbus::blocking::fdo::DBusProxy;
use zbus::blocking::{Connection, Proxy};
use zbus::names::BusName;

use super::gpu::{self, DrmClientKey, DrmClientSample};
use super::launchers::{self, InstalledGame};
use super::{Playing, steam};

/// Where Steam keeps registry.vdf under the home folder: installed from the distribution's
/// packages, as a Flatpak, and as a Snap.
const STEAM_REGISTRY_FILES: [&str; 3] = [
    ".steam/registry.vdf",
    ".var/app/com.valvesoftware.Steam/.steam/registry.vdf",
    "snap/steam/common/.steam/registry.vdf",
];

/// gamemoded's name on the session bus.
const GAME_MODE_NAME: &str = "com.feralinteractive.GameMode";
/// gamemoded's object.
const GAME_MODE_PATH: &str = "/com/feralinteractive/GameMode";
/// gamemoded's interface, whose ClientCount is the number of games it runs for.
const GAME_MODE_INTERFACE: &str = "com.feralinteractive.GameMode";

/// Reused session D-Bus connection so polling gamemoded doesn't open a new socket every look.
static SESSION_BUS: Mutex<Option<Connection>> = Mutex::new(None);

/// The game Steam runs, by the first registry.vdf that names one; none without Steam.
/// If Steam crashed while a game ran, `RunningAppID` can stay non-zero on disk, so a recorded
/// `SteamPID` (or sibling `steam.pid`) that is no longer alive in `/proc` is treated as stale.
pub fn steam_game() -> Result<Option<Playing>, String> {
    let Some(home) = home_dir() else {
        return Ok(None);
    };
    for file in STEAM_REGISTRY_FILES.map(|file| home.join(file)) {
        let Ok(vdf) = std::fs::read_to_string(&file) else {
            continue;
        };
        let Some(playing) = steam::running_app_id(&vdf).and_then(steam::playing_for) else {
            continue;
        };
        if !steam_is_alive(&vdf, &file) {
            continue;
        }
        return Ok(Some(playing));
    }
    Ok(None)
}

/// Whether the Steam instance that wrote `registry_file` appears alive (or no PID was recorded).
fn steam_is_alive(vdf: &str, registry_file: &Path) -> bool {
    let pid = steam::steam_pid(vdf).or_else(|| {
        std::fs::read_to_string(registry_file.with_file_name("steam.pid"))
            .ok()
            .and_then(|text| text.trim().parse().ok())
    });
    match pid {
        Some(pid) if pid > 0 => Path::new("/proc").join(pid.to_string()).exists(),
        _ => true,
    }
}

/// The games gamemode runs for; none when it isn't running, or there's no session bus (a
/// scheduled scan without a desktop). gamemoded is started by D-Bus when it's called, so it is
/// only asked once it is there.
pub fn feral_game_mode() -> Result<Option<Playing>, String> {
    let mut cached = SESSION_BUS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if cached.is_none() {
        let Ok(connection) = Connection::session() else {
            return Ok(None);
        };
        *cached = Some(connection);
    }
    let connection = cached.as_ref().expect("set above");
    let answer = query_feral_game_mode(connection);
    if answer.is_err() {
        // Drop the cached connection so a restarted session bus reconnects on the next look.
        *cached = None;
    }
    answer
}

fn query_feral_game_mode(connection: &Connection) -> Result<Option<Playing>, String> {
    if !game_mode_runs(connection)? {
        return Ok(None);
    }
    let proxy = Proxy::new(connection, GAME_MODE_NAME, GAME_MODE_PATH, GAME_MODE_INTERFACE)
        .map_err(|e| format!("gamemode couldn't be asked: {e}"))?;
    let games: i32 = proxy
        .get_property("ClientCount")
        .map_err(|e| format!("gamemode didn't say how many games it runs: {e}"))?;
    Ok((games > 0).then_some(Playing::GameMode { games }))
}

/// Whether gamemoded is on the session bus now.
fn game_mode_runs(connection: &Connection) -> Result<bool, String> {
    let bus = DBusProxy::new(connection).map_err(|e| format!("the session bus couldn't be asked: {e}"))?;
    let name = BusName::try_from(GAME_MODE_NAME).map_err(|e| e.to_string())?;
    bus.name_has_owner(name)
        .map_err(|e| format!("the session bus didn't say whether gamemode runs: {e}"))
}

/// Whether a running process belongs to a game installed by native Epic Games Launcher v2 or
/// Heroic/Legendary (Epic, GOG, Amazon Games).
pub fn launcher_game() -> Result<Option<Playing>, String> {
    let games = installed_launcher_games();
    if games.is_empty() {
        return Ok(None);
    }
    let this_app = std::process::id();
    for pid in proc_pids() {
        if pid == this_app {
            continue;
        }
        let exe = proc_exe(pid);
        if let Some(exe_path) = exe.as_deref()
            && let Some(game) = launchers::game_holding_linux(exe_path, &games)
        {
            return Ok(Some(Playing::LauncherGame {
                launcher: game.launcher,
                game: game.name.clone(),
            }));
        }
        let cmdline = proc_cmdline(pid);
        if let Some(game) = match_cmdline_against_games(exe.as_deref(), &cmdline, &games) {
            return Ok(Some(Playing::LauncherGame {
                launcher: game.launcher,
                game: game.name.clone(),
            }));
        }
    }
    Ok(None)
}

/// Matches a process's command line against installed game folders: arg 0 directly (Wine/Proton
/// puts the Windows `.exe` path there), and any argument when the process is a Wine/Proton game
/// runner (so Proton's `python3 .../proton waitforexitandrun /path/to/game.exe` matches too,
/// without matching a shell or editor that merely opened a file in a game folder).
fn match_cmdline_against_games<'a>(
    exe: Option<&str>,
    cmdline: &[String],
    games: &'a [InstalledGame],
) -> Option<&'a InstalledGame> {
    let first = cmdline.first()?;
    if let Some(game) = launchers::game_holding_linux(first, games) {
        return Some(game);
    }
    if is_game_runner(exe, cmdline) {
        for arg in cmdline.iter().skip(1) {
            if let Some(game) = launchers::game_holding_linux(arg, games) {
                return Some(game);
            }
        }
    }
    None
}

/// Whether a process is a Wine/Proton/Steam compatibility wrapper launching a game executable.
fn is_game_runner(exe: Option<&str>, cmdline: &[String]) -> bool {
    let exe_name = exe.map(file_name).unwrap_or_default().to_ascii_lowercase();
    if exe_name.starts_with("wine")
        || exe_name == "proton"
        || exe_name == "umu-run"
        || exe_name == "reaper"
        || exe_name.starts_with("pressure-vessel")
    {
        return true;
    }
    // Proton itself runs under python3: `python3 [-u] /.../GE-Proton10-34/proton waitforexitandrun ...`
    if exe_name.starts_with("python") {
        return cmdline.iter().skip(1).take(3).any(|arg| {
            let script_name = file_name(arg).to_ascii_lowercase();
            script_name == "proton" || script_name == "umu-run"
        });
    }
    false
}

/// Installed games from native Epic Games Launcher v2 and Heroic/Legendary (native + Flatpak).
fn installed_launcher_games() -> Vec<InstalledGame> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let heroic_flatpak_config = home.join(".var/app/com.heroicgameslauncher.hgl/config");

    let mut games = Vec::new();

    if let Ok(jsonl) = std::fs::read_to_string(data_home.join("com.epicgames.eglv2/installations.jsonl")) {
        games.extend(launchers::epic_v2_games(&jsonl));
    }

    for config_root in [&config_home, &heroic_flatpak_config] {
        if let Ok(json) = std::fs::read_to_string(config_root.join("heroic/legendaryConfig/legendary/installed.json")) {
            games.extend(launchers::heroic_legendary_games(&json));
        }
        if let Ok(json) = std::fs::read_to_string(config_root.join("heroic/gog_store/installed.json")) {
            games.extend(launchers::heroic_gog_games(&json));
        }
        if let Ok(json) = std::fs::read_to_string(config_root.join("heroic/nile_config/nile/installed.json")) {
            games.extend(launchers::heroic_nile_games(&json));
        }
    }
    if let Ok(json) = std::fs::read_to_string(config_home.join("legendary/installed.json")) {
        games.extend(launchers::heroic_legendary_games(&json));
    }

    games
}

/// Whether a Linux gaming wrapper or overlay runs: `gamescope`, Lutris's `lutris-wrapper`, or
/// `MangoHud` loaded into a process holding a `/dev/dri/*` render device.
pub fn wrapper_game() -> Result<Option<Playing>, String> {
    let this_app = std::process::id();
    let mut mangohud: Option<Playing> = None;

    for pid in proc_pids() {
        if pid == this_app {
            continue;
        }
        let comm = proc_comm(pid);
        let exe = proc_exe(pid);

        if is_gamescope(comm.as_deref(), exe.as_deref()) {
            return Ok(Some(Playing::GameWrapper {
                wrapper: "gamescope",
                program: None,
            }));
        }

        let cmdline = if is_possible_lutris_wrapper(comm.as_deref(), exe.as_deref()) {
            Some(proc_cmdline(pid))
        } else {
            None
        };
        if let Some(args) = cmdline.as_deref()
            && let Some(game) = lutris_wrapper_game(comm.as_deref(), args)
        {
            return Ok(Some(Playing::GameWrapper {
                wrapper: "Lutris",
                program: game,
            }));
        }

        if mangohud.is_none() && has_drm_fd(pid) {
            let args = cmdline.unwrap_or_else(|| proc_cmdline(pid));
            let name = process_display_name(exe.as_deref(), comm.as_deref(), &args);
            if name.as_deref().is_some_and(gpu::is_not_game) {
                continue;
            }
            if let Ok(maps) = std::fs::read_to_string(format!("/proc/{pid}/maps"))
                && has_mangohud_map(&maps)
            {
                mangohud = Some(Playing::GameWrapper {
                    wrapper: "MangoHud",
                    program: name,
                });
            }
        }
    }

    Ok(mangohud)
}

fn is_gamescope(comm: Option<&str>, exe: Option<&str>) -> bool {
    comm.is_some_and(|name| name.eq_ignore_ascii_case("gamescope"))
        || exe.is_some_and(|path| file_name(path).eq_ignore_ascii_case("gamescope"))
}

fn is_possible_lutris_wrapper(comm: Option<&str>, exe: Option<&str>) -> bool {
    if comm.is_some_and(|name| name.eq_ignore_ascii_case("lutris-wrapper")) {
        return true;
    }
    exe.is_some_and(|path| {
        let name = file_name(path).to_ascii_lowercase();
        name == "lutris-wrapper" || name.starts_with("python")
    })
}

/// If `comm`/`cmdline` is Lutris's `lutris-wrapper`, returns `Some(game_title)` (where the title
/// may be `None` if unavailable); returns `None` for any other process.
fn lutris_wrapper_game(comm: Option<&str>, cmdline: &[String]) -> Option<Option<String>> {
    let wrapper_pos = cmdline
        .iter()
        .take(3)
        .position(|arg| file_name(arg).eq_ignore_ascii_case("lutris-wrapper"));
    let index = match wrapper_pos {
        Some(pos) => pos,
        None if comm.is_some_and(|name| name.eq_ignore_ascii_case("lutris-wrapper")) => 0,
        None => return None,
    };
    let title = cmdline
        .get(index + 1)
        .map(|arg| arg.trim())
        .filter(|arg| !arg.is_empty() && !arg.starts_with('-'))
        .map(ToString::to_string);
    Some(title)
}

/// Whether a `/proc/<pid>/maps` listing contains a MangoHud shared library.
fn has_mangohud_map(maps: &str) -> bool {
    maps.to_ascii_lowercase().contains("libmangohud")
}

/// Per-process 3D GPU counters from `/proc/<pid>/fdinfo/<fd>`, initialized with the app so the
/// first look already has a baseline to average from.
pub struct GpuWatch {
    previous: HashMap<DrmClientKey, DrmClientSample>,
    at: Instant,
}

impl Default for GpuWatch {
    fn default() -> Self {
        GpuWatch {
            previous: sample_drm_clients(),
            at: Instant::now(),
        }
    }
}

impl GpuWatch {
    /// The program that kept a 3D DRM engine busy enough since the last look to be a game
    /// (`gpu::heavy_app`). JobFinder itself and the compositors/model servers in `gpu::NOT_GAMES`
    /// don't count.
    pub fn heavy_app(&mut self) -> Result<Option<Playing>, String> {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.at);
        let current = sample_drm_clients();
        let previous = std::mem::replace(&mut self.previous, current);
        self.at = now;

        let this_app = std::process::id();
        for (pid, share) in gpu::busiest_drm_processes(&previous, &self.previous, elapsed) {
            if share < gpu::GAME_SHARE {
                break;
            }
            if pid == this_app {
                continue;
            }
            let exe = proc_exe(pid);
            let comm = proc_comm(pid);
            let cmdline = proc_cmdline(pid);
            let Some(program) = process_display_name(exe.as_deref(), comm.as_deref(), &cmdline) else {
                continue;
            };
            if let Some(playing) = gpu::heavy_app(&program, share) {
                return Ok(Some(playing));
            }
        }
        Ok(None)
    }
}

/// Reads all readable `/proc/<pid>/fdinfo/<fd>` files whose fd targets `/dev/dri/*`, deduplicated
/// by `(drm-pdev, drm-client-id)` keeping the smallest PID for determinism across forked children.
fn sample_drm_clients() -> HashMap<DrmClientKey, DrmClientSample> {
    let mut clients: HashMap<DrmClientKey, DrmClientSample> = HashMap::new();
    for pid in proc_pids() {
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for entry in fds.filter_map(Result::ok) {
            let Ok(target) = std::fs::read_link(entry.path()) else {
                continue;
            };
            if !target.to_string_lossy().starts_with("/dev/dri/") {
                continue;
            }
            let fd_name = entry.file_name();
            let fdinfo_path = PathBuf::from(format!("/proc/{pid}/fdinfo")).join(fd_name);
            let Ok(text) = std::fs::read_to_string(fdinfo_path) else {
                continue;
            };
            let Some((key, sample)) = gpu::parse_drm_fdinfo(pid, &text) else {
                continue;
            };
            clients
                .entry(key)
                .and_modify(|existing| {
                    if sample.pid < existing.pid {
                        *existing = sample.clone();
                    }
                })
                .or_insert(sample);
        }
    }
    clients
}

/// Whether `pid` currently has at least one `/dev/dri/*` file descriptor open.
fn has_drm_fd(pid: u32) -> bool {
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    fds.filter_map(Result::ok)
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .any(|target| target.to_string_lossy().starts_with("/dev/dri/"))
}

/// Readable display name for a Linux or Wine/Proton process: prefers the Windows `.exe` name from
/// `cmdline[0]` (since Proton's `/proc/<pid>/exe` is `wine64-preloader` and `comm` is truncated to
/// 15 bytes), otherwise `/proc/<pid>/exe`'s basename, falling back to `/proc/<pid>/comm`.
fn process_display_name(exe: Option<&str>, comm: Option<&str>, cmdline: &[String]) -> Option<String> {
    if let Some(first) = cmdline.first() {
        let candidate = file_name(first.trim().trim_matches('"').trim_matches('\''));
        if candidate.len() > 4 && candidate[candidate.len() - 4..].eq_ignore_ascii_case(".exe") {
            return Some(candidate.to_string());
        }
    }
    if let Some(path) = exe {
        let name = file_name(path);
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    comm.map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToString::to_string)
}

fn proc_pids() -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .collect()
}

fn proc_comm(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn proc_exe(pid: u32) -> Option<String> {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|path| path.to_string_lossy().into_owned())
}

fn proc_cmdline(pid: u32) -> Vec<String> {
    let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return Vec::new();
    };
    bytes
        .split(|byte| *byte == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect()
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wine_proton_process_uses_exe_name_from_cmdline() {
        let cmdline = vec![
            r"Z:\home\jkh\Games\Fortnite\FortniteGame\Binaries\Win64\FortniteClient-Win64-Shipping.exe".to_string(),
            "-epicapp=Fortnite".to_string(),
        ];
        assert_eq!(
            process_display_name(
                Some(
                    "/home/jkh/.local/share/com.epicgames.eglv2/compat/runtime/GE-Proton10-34/files/bin/wine64-preloader"
                ),
                Some("FortniteClient-"),
                &cmdline,
            ),
            Some("FortniteClient-Win64-Shipping.exe".to_string())
        );
        assert_eq!(
            process_display_name(
                Some("/usr/bin/Hyprland"),
                Some("Hyprland"),
                &["/usr/bin/Hyprland".to_string()],
            ),
            Some("Hyprland".to_string())
        );
    }

    #[test]
    fn proton_wrapper_and_wine_game_match_installed_epic_folder_but_shells_do_not() {
        let games = vec![InstalledGame {
            launcher: launchers::EPIC_GAMES,
            name: "Fortnite".to_string(),
            folder: "/home/jkh/Games/Fortnite".to_string(),
        }];
        let proton_cmdline = vec![
            "/usr/bin/python3".to_string(),
            "-u".to_string(),
            "/home/jkh/.local/share/com.epicgames.eglv2/compat/runtime/GE-Proton10-34/proton".to_string(),
            "waitforexitandrun".to_string(),
            "/home/jkh/Games/Fortnite/FortniteGame/Binaries/Win64/FortniteBootstrapper.exe".to_string(),
        ];
        assert_eq!(
            match_cmdline_against_games(Some("/usr/bin/python3"), &proton_cmdline, &games).map(|g| g.name.as_str()),
            Some("Fortnite")
        );

        let wine_cmdline = vec![
            r"Z:\home\jkh\Games\Fortnite\FortniteGame\Binaries\Win64\FortniteClient-Win64-Shipping.exe".to_string(),
        ];
        assert_eq!(
            match_cmdline_against_games(Some("/usr/bin/wine64-preloader"), &wine_cmdline, &games)
                .map(|g| g.name.as_str()),
            Some("Fortnite")
        );

        // An editor or cat looking at a file inside the game folder does not count as playing.
        let editor_cmdline = vec![
            "/usr/bin/vim".to_string(),
            "/home/jkh/Games/Fortnite/readme.txt".to_string(),
        ];
        assert_eq!(
            match_cmdline_against_games(Some("/usr/bin/vim"), &editor_cmdline, &games),
            None
        );
    }

    #[test]
    fn lutris_wrapper_extracts_game_title_and_ignores_lutris_gui() {
        let running = vec![
            "/usr/bin/python3".to_string(),
            "/usr/share/lutris/bin/lutris-wrapper".to_string(),
            "Cyberpunk 2077".to_string(),
            "0".to_string(),
        ];
        assert_eq!(
            lutris_wrapper_game(Some("lutris-wrapper"), &running),
            Some(Some("Cyberpunk 2077".to_string()))
        );
        let gui = vec!["/usr/bin/python3".to_string(), "/usr/bin/lutris".to_string()];
        assert_eq!(lutris_wrapper_game(Some("lutris"), &gui), None);
    }

    #[test]
    fn mangohud_maps_detection_matches_shared_library() {
        let maps = "7f1234000000-7f1234050000 r-xp 00000000 00:1a 123 /usr/lib/mangohud/libMangoHud.so\n";
        assert!(has_mangohud_map(maps));
        assert!(!has_mangohud_map(
            "7f1234000000-7f1234050000 r-xp 00000000 00:1a 123 /usr/lib/libvulkan.so.1\n"
        ));
    }

    #[test]
    fn live_linux_signals_run_without_error() {
        assert!(steam_game().is_ok());
        assert!(feral_game_mode().is_ok());
        assert!(launcher_game().is_ok());
        assert!(wrapper_game().is_ok());
        let mut gpu = GpuWatch::default();
        assert!(gpu.heavy_app().is_ok());
    }
}
