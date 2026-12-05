//! The games launchers installed, as their folders: a program in one of them is that game (or its
//! own helper). Neither Epic Games nor Battle.net nor Heroic says which game runs, as Steam does.
//!
//! On Windows (`windows` reads the files and the registry):
//! - Epic Games keeps one manifest per installed game, a JSON `.item` file under
//!   `%ProgramData%\Epic\EpicGamesLauncher\Data\Manifests`, naming `DisplayName` and
//!   `InstallLocation` (`epic_game` reads one).
//! - Battle.net registers each Blizzard game with Windows' installed programs, publisher
//!   "Blizzard Entertainment", with its `InstallLocation` (`blizzard_game` weighs one); the
//!   Battle.net app itself is registered the same way and isn't a game.
//!
//! On Linux (`linux` reads the files and matches running processes in `/proc`):
//! - Native Epic Games Launcher v2 keeps an append-only `installations.jsonl` under
//!   `~/.local/share/com.epicgames.eglv2/` (`epic_v2_games`).
//! - Heroic Games Launcher (native and Flatpak) and standalone Legendary keep `installed.json`
//!   files for Epic (`heroic_legendary_games`), GOG (`heroic_gog_games`), and Amazon/Nile
//!   (`heroic_nile_games`).

#[cfg(any(target_os = "linux", test))]
use std::collections::HashMap;
#[cfg(any(windows, test))]
use std::path::Path;

#[cfg(any(target_os = "linux", test))]
use indexmap::IndexMap;
use serde::Deserialize;

/// What the launcher is called in the log.
pub const EPIC_GAMES: &str = "Epic Games";
/// What the launcher is called in the log.
#[cfg(any(windows, test))]
pub const BATTLE_NET: &str = "Battle.net";
/// What the launcher is called in the log.
#[cfg(any(target_os = "linux", test))]
pub const GOG: &str = "GOG";
/// What the launcher is called in the log.
#[cfg(any(target_os = "linux", test))]
pub const AMAZON_GAMES: &str = "Amazon Games";

/// The publisher Battle.net registers Blizzard's games under.
#[cfg(any(windows, test))]
const BLIZZARD_PUBLISHER: &str = "Blizzard Entertainment";
/// What Battle.net registers itself as, with the same publisher.
#[cfg(any(windows, test))]
const BATTLE_NET_APP: &str = "Battle.net";

/// A game a launcher installed: its name, and the folder it's in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledGame {
    pub launcher: &'static str,
    pub name: String,
    pub folder: String,
}

/// The fields of a Windows Epic Games manifest that say what and where the game is.
#[cfg(any(windows, test))]
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct EpicManifest {
    display_name: String,
    install_location: String,
}

/// The game a Windows Epic Games manifest's text names, or None when it isn't a manifest or names
/// no folder.
#[cfg(any(windows, test))]
pub fn epic_game(manifest: &str) -> Option<InstalledGame> {
    let manifest: EpicManifest = serde_json::from_str(manifest).ok()?;
    installed(EPIC_GAMES, manifest.display_name, manifest.install_location)
}

/// The Blizzard game an installed program's entry is, or None for another publisher's program,
/// the Battle.net app itself, or one without a folder.
#[cfg(any(windows, test))]
pub fn blizzard_game(publisher: &str, name: &str, folder: &str) -> Option<InstalledGame> {
    let blizzards = publisher.trim().eq_ignore_ascii_case(BLIZZARD_PUBLISHER);
    if !blizzards || name.trim().eq_ignore_ascii_case(BATTLE_NET_APP) {
        return None;
    }
    installed(BATTLE_NET, name.trim().to_string(), folder.to_string())
}

/// One entry in the native Linux Epic Games Launcher v2's `installations.jsonl`.
#[cfg(any(target_os = "linux", test))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EpicV2Entry {
    installation_id: Option<String>,
    #[serde(default)]
    complete: bool,
    dir: Option<String>,
    display_name: Option<String>,
    title: Option<String>,
    artifact_id: Option<String>,
}

/// The completed games named by Epic Games Launcher v2's append-only `installations.jsonl`,
/// keeping the latest record for each `installationId`.
#[cfg(any(target_os = "linux", test))]
pub fn epic_v2_games(jsonl: &str) -> Vec<InstalledGame> {
    let mut latest: IndexMap<String, EpicV2Entry> = IndexMap::new();
    for line in jsonl.lines() {
        let Ok(entry) = serde_json::from_str::<EpicV2Entry>(line) else {
            continue;
        };
        let Some(id) = entry.installation_id.as_ref().filter(|id| !id.is_empty()) else {
            continue;
        };
        latest.insert(id.clone(), entry);
    }
    latest
        .into_values()
        .filter(|entry| entry.complete)
        .filter_map(|entry| {
            let folder = entry.dir?;
            let name = first_non_empty([
                entry.display_name.as_deref(),
                entry.title.as_deref(),
                entry.artifact_id.as_deref(),
            ])
            .unwrap_or_else(|| folder_name(&folder));
            installed(EPIC_GAMES, name, folder)
        })
        .collect()
}

/// One entry in Heroic/Legendary's `installed.json` (keyed by app name).
#[cfg(any(target_os = "linux", test))]
#[derive(Deserialize)]
struct LegendaryEntry {
    title: Option<String>,
    install_path: Option<String>,
}

/// The Epic games installed by Heroic or standalone Legendary (`legendary/installed.json`).
#[cfg(any(target_os = "linux", test))]
pub fn heroic_legendary_games(json: &str) -> Vec<InstalledGame> {
    let Ok(entries) = serde_json::from_str::<HashMap<String, LegendaryEntry>>(json) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter_map(|(app_name, entry)| {
            let folder = entry.install_path?;
            let name = first_non_empty([entry.title.as_deref(), Some(app_name.as_str())])
                .unwrap_or_else(|| folder_name(&folder));
            installed(EPIC_GAMES, name, folder)
        })
        .collect()
}

/// Heroic's `gog_store/installed.json`.
#[cfg(any(target_os = "linux", test))]
#[derive(Deserialize)]
struct HeroicGogFile {
    #[serde(default)]
    installed: Vec<HeroicGogEntry>,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Deserialize)]
struct HeroicGogEntry {
    title: Option<String>,
    #[serde(rename = "appName")]
    app_name: Option<String>,
    install_path: Option<String>,
}

/// The GOG games installed by Heroic (`gog_store/installed.json`).
#[cfg(any(target_os = "linux", test))]
pub fn heroic_gog_games(json: &str) -> Vec<InstalledGame> {
    let Ok(file) = serde_json::from_str::<HeroicGogFile>(json) else {
        return Vec::new();
    };
    file.installed
        .into_iter()
        .filter_map(|entry| {
            let folder = entry.install_path?;
            let folder_title = folder_name(&folder);
            let name = first_non_empty([
                entry.title.as_deref(),
                Some(folder_title.as_str()),
                entry.app_name.as_deref(),
            ])?;
            installed(GOG, name, folder)
        })
        .collect()
}

/// One entry in Heroic's `nile/installed.json`.
#[cfg(any(target_os = "linux", test))]
#[derive(Deserialize)]
struct HeroicNileEntry {
    title: Option<String>,
    path: Option<String>,
}

/// The Amazon Games installed by Heroic (`nile/installed.json`).
#[cfg(any(target_os = "linux", test))]
pub fn heroic_nile_games(json: &str) -> Vec<InstalledGame> {
    let Ok(entries) = serde_json::from_str::<Vec<HeroicNileEntry>>(json) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter_map(|entry| {
            let folder = entry.path?;
            let name = first_non_empty([entry.title.as_deref()]).unwrap_or_else(|| folder_name(&folder));
            installed(AMAZON_GAMES, name, folder)
        })
        .collect()
}

#[cfg(any(target_os = "linux", test))]
fn first_non_empty<const N: usize>(candidates: [Option<&str>; N]) -> Option<String> {
    candidates
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(ToString::to_string)
}

#[cfg(any(target_os = "linux", test))]
fn folder_name(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['\\', '/']);
    trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).to_string()
}

fn installed(launcher: &'static str, name: String, folder: String) -> Option<InstalledGame> {
    let folder = folder.trim().trim_end_matches(['\\', '/']).to_string();
    (!folder.is_empty()).then_some(InstalledGame { launcher, name, folder })
}

/// The game whose folder holds program (a full path), comparing without regard to case or to /
/// and \.
pub fn game_holding<'a>(program: &str, games: &'a [InstalledGame]) -> Option<&'a InstalledGame> {
    let program = comparable(program);
    games.iter().find(|game| {
        let folder = comparable(&game.folder);
        program.len() > folder.len() && program.starts_with(&folder) && program[folder.len()..].starts_with('\\')
    })
}

/// Normalizes a Linux path or Wine `Z:\...` path into a POSIX path, or None if it isn't absolute.
#[cfg(any(target_os = "linux", test))]
pub fn normalize_linux_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    if let Some(rest) = trimmed
        .strip_prefix("Z:\\")
        .or_else(|| trimmed.strip_prefix("z:\\"))
        .or_else(|| trimmed.strip_prefix("Z:/"))
        .or_else(|| trimmed.strip_prefix("z:/"))
    {
        return Some(format!("/{}", rest.replace('\\', "/")));
    }
    trimmed.starts_with('/').then(|| trimmed.to_string())
}

/// The installed Linux game whose folder holds a Linux or Wine `Z:\...` executable path.
#[cfg(any(target_os = "linux", test))]
pub fn game_holding_linux<'a>(raw_program: &str, games: &'a [InstalledGame]) -> Option<&'a InstalledGame> {
    let normalized = normalize_linux_path(raw_program)?;
    game_holding(&normalized, games)
}

/// path in lower case with \ between its parts.
fn comparable(path: &str) -> String {
    path.replace('/', "\\").to_lowercase()
}

/// Whether path is an Epic Games manifest (a .item file).
#[cfg(any(windows, test))]
pub fn is_epic_manifest(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("item"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A trimmed manifest as the Epic Games launcher writes it on Windows.
    const FORTNITE_MANIFEST: &str = r#"{
        "FormatVersion": 0,
        "DisplayName": "Fortnite",
        "InstallLocation": "C:\\Program Files\\Epic Games\\Fortnite",
        "LaunchExecutable": "FortniteGame/Binaries/Win64/FortniteLauncher.exe",
        "AppName": "Fortnite"
    }"#;

    const EPIC_V2_JSONL: &str = r#"{"version":1,"writtenAt":"2026-12-05T15:20:01Z","entries":3}
{"installationId":"2884","complete":false,"dir":"/home/jkh/Games/Fortnite","artifactId":"Fortnite"}
{"installationId":"2884","complete":true,"dir":"/home/jkh/Games/Fortnite","artifactId":"Fortnite"}
{"installationId":"9999","complete":true,"dir":"/home/jkh/Games/OldGame","artifactId":"OldGame"}
{"installationId":"9999","complete":false,"dir":"/home/jkh/Games/OldGame","artifactId":"OldGame"}
"#;

    #[test]
    fn an_epic_manifest_names_its_game_and_folder() {
        let game = epic_game(FORTNITE_MANIFEST).unwrap();
        assert_eq!(game.launcher, EPIC_GAMES);
        assert_eq!(game.name, "Fortnite");
        assert_eq!(game.folder, r"C:\Program Files\Epic Games\Fortnite");
        assert_eq!(epic_game("not json"), None);
        assert_eq!(epic_game(r#"{"DisplayName": "x", "InstallLocation": ""}"#), None);
    }

    #[test]
    fn only_item_files_are_manifests() {
        assert!(is_epic_manifest(Path::new(r"Manifests\0A1B2C.item")));
        assert!(!is_epic_manifest(Path::new(r"Manifests\Pending")));
    }

    #[test]
    fn only_blizzards_games_count_not_battle_net_itself() {
        let wow = blizzard_game(
            "Blizzard Entertainment",
            "World of Warcraft",
            r"C:\Games\World of Warcraft\",
        );
        assert_eq!(wow.unwrap().folder, r"C:\Games\World of Warcraft");
        assert_eq!(
            blizzard_game("Blizzard Entertainment", "Battle.net", r"C:\Battle.net"),
            None
        );
        assert_eq!(blizzard_game("Valve", "Steam", r"C:\Steam"), None);
    }

    #[test]
    fn a_program_in_a_games_folder_is_that_game() {
        let games = [epic_game(FORTNITE_MANIFEST).unwrap()];
        let program =
            r"c:\program files\epic games\fortnite\FortniteGame\Binaries\Win64\FortniteClient-Win64-Shipping.exe";
        assert_eq!(
            game_holding(program, &games).map(|game| game.name.as_str()),
            Some("Fortnite")
        );
        // A folder whose name only starts the same isn't the game's.
        let beside = r"C:\Program Files\Epic Games\FortniteTools\tool.exe";
        assert_eq!(game_holding(beside, &games), None);
    }

    #[test]
    fn epic_v2_jsonl_keeps_latest_completed_installs() {
        let games = epic_v2_games(EPIC_V2_JSONL);
        assert_eq!(
            games,
            vec![InstalledGame {
                launcher: EPIC_GAMES,
                name: "Fortnite".to_string(),
                folder: "/home/jkh/Games/Fortnite".to_string(),
            }]
        );
    }

    #[test]
    fn heroic_manifests_cover_epic_gog_and_amazon() {
        let legendary = r#"{"Sugar": {"title": "Rocket League", "install_path": "/home/jkh/Games/RocketLeague"}}"#;
        assert_eq!(
            heroic_legendary_games(legendary),
            vec![InstalledGame {
                launcher: EPIC_GAMES,
                name: "Rocket League".to_string(),
                folder: "/home/jkh/Games/RocketLeague".to_string(),
            }]
        );

        let gog = r#"{"installed": [{"appName": "1207658924", "install_path": "/home/jkh/Games/Cyberpunk 2077"}]}"#;
        assert_eq!(
            heroic_gog_games(gog),
            vec![InstalledGame {
                launcher: GOG,
                name: "Cyberpunk 2077".to_string(),
                folder: "/home/jkh/Games/Cyberpunk 2077".to_string(),
            }]
        );

        let nile = r#"[{"id": "amzn1", "path": "/home/jkh/Games/Fallout"}]"#;
        assert_eq!(
            heroic_nile_games(nile),
            vec![InstalledGame {
                launcher: AMAZON_GAMES,
                name: "Fallout".to_string(),
                folder: "/home/jkh/Games/Fallout".to_string(),
            }]
        );
    }

    #[test]
    fn linux_game_matching_handles_wine_z_drive_and_native_paths() {
        let games = epic_v2_games(EPIC_V2_JSONL);
        let wine_path = r#"Z:\home\jkh\Games\Fortnite\FortniteGame\Binaries\Win64\FortniteClient-Win64-Shipping.exe"#;
        assert_eq!(
            game_holding_linux(wine_path, &games).map(|game| game.name.as_str()),
            Some("Fortnite")
        );
        let native_path = "/home/jkh/Games/Fortnite/FortniteGame/Binaries/Win64/FortniteBootstrapper.exe";
        assert_eq!(
            game_holding_linux(native_path, &games).map(|game| game.name.as_str()),
            Some("Fortnite")
        );
        assert_eq!(game_holding_linux("-epicapp=Fortnite", &games), None);
    }
}
