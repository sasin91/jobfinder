//! What Steam says about the game it runs: its RunningAppID, 0 while none runs. Windows keeps it
//! in the registry (windows), Linux in Steam's registry.vdf (linux reads the file, running_app_id
//! reads the number from it).

use super::Playing;

/// Steam's app ID while no game runs.
const NO_APP: u32 = 0;

/// Steam apps that run all day without being games, so their app ID doesn't count as gaming:
/// Wallpaper Engine (431960), which draws the desktop background.
const NOT_GAMES: [u32; 1] = [431_960];

/// The Playing app_id says: None for NO_APP and NOT_GAMES.
pub fn playing_for(app_id: u32) -> Option<Playing> {
    let gaming = app_id != NO_APP && !NOT_GAMES.contains(&app_id);
    gaming.then_some(Playing::Steam { app_id })
}

/// The RunningAppID in a registry.vdf's text (`"RunningAppID" "570"`, tabs between), or None
/// without one.
#[cfg(any(target_os = "linux", test))]
pub fn running_app_id(vdf: &str) -> Option<u32> {
    vdf_u32(vdf, "RunningAppID")
}

/// The SteamPID in a registry.vdf's text (`"SteamPID" "48989"`), or None without one.
#[cfg(any(target_os = "linux", test))]
pub fn steam_pid(vdf: &str) -> Option<u32> {
    vdf_u32(vdf, "SteamPID")
}

#[cfg(any(target_os = "linux", test))]
fn vdf_u32(vdf: &str, key: &str) -> Option<u32> {
    vdf.lines().find_map(|line| {
        let mut quoted = line.split('"').skip(1).step_by(2);
        let name = quoted.next()?;
        if !name.eq_ignore_ascii_case(key) {
            return None;
        }
        quoted.next()?.trim().parse().ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A trimmed registry.vdf as Steam on Linux writes it.
    const REGISTRY_VDF: &str = r#""Registry"
{
	"HKLM"
	{
		"Software"
		{
			"Valve"
			{
				"Steam"
				{
					"SteamPID"		"48989"
				}
			}
		}
	}
	"HKCU"
	{
		"Software"
		{
			"Valve"
			{
				"Steam"
				{
					"language"		"english"
					"RunningAppID"		"570"
					"SourceModInstallPath"		"/home/jonas/.steam/steam/steamapps/sourcemods"
				}
			}
		}
	}
}"#;

    #[test]
    fn the_running_game_is_read_from_registry_vdf() {
        assert_eq!(running_app_id(REGISTRY_VDF), Some(570));
        assert_eq!(steam_pid(REGISTRY_VDF), Some(48_989));
        assert_eq!(running_app_id(&REGISTRY_VDF.replace("\"570\"", "\"0\"")), Some(0));
        assert_eq!(running_app_id("\"Registry\"\n{\n}"), None);
        assert_eq!(steam_pid("\"Registry\"\n{\n}"), None);
    }

    #[test]
    fn only_a_game_counts() {
        assert_eq!(playing_for(570), Some(Playing::Steam { app_id: 570 }));
        assert_eq!(playing_for(NO_APP), None);
        assert_eq!(playing_for(431_960), None);
    }
}
