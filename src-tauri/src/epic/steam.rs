//! Detecting that the Epic launcher was started through Steam (a Non-Steam
//! shortcut) and relaunching it the same way.
//!
//! Why: a launcher started by Steam is a child of Steam's "game" session
//! (overlay, Steam Input, playtime, "running" state). A switch kills the
//! launcher; relaunching it directly would leave Steam showing the shortcut as
//! stopped and the new launcher without any of Steam's integration. So when
//! the launcher came from Steam, it is relaunched via `steam://rungameid/<id>`.

use std::ffi::OsString;
use std::path::PathBuf;

use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

/// Env vars Steam injects into every process it launches (inherited by the
/// children the launcher spawns, e.g. across its own `-ForcedRestart`).
const GAME_ID_VARS: [&str; 2] = ["SteamGameId", "SteamOverlayGameId"];

/// Image name of the launcher's main process.
const LAUNCHER_IMAGE: &str = "EpicGamesLauncher.exe";

/// `steam://rungameid/<this>` for the shortcut Steam launched the launcher from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SteamLaunch {
    pub game_id: u64,
}

/// Find the Steam game id in an environment block (`KEY=value` entries).
/// Windows env names are case-insensitive.
pub fn game_id_from_env<I, S>(env: I) -> Option<u64>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    for entry in env {
        let Some((key, value)) = entry.as_ref().split_once('=') else {
            continue;
        };
        if GAME_ID_VARS.iter().any(|v| v.eq_ignore_ascii_case(key)) {
            if let Ok(id) = value.trim().parse::<u64>() {
                if id != 0 {
                    return Some(id);
                }
            }
        }
    }
    None
}

/// Was the launcher started through Steam? Looks at the environment of every
/// running launcher process. Must be called BEFORE the launcher is killed.
pub fn detect_launch() -> Option<SteamLaunch> {
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_environ(UpdateKind::Always),
    );
    sys.processes()
        .values()
        .filter(|p| p.name().to_string_lossy().eq_ignore_ascii_case(LAUNCHER_IMAGE))
        .find_map(|p| {
            game_id_from_env(p.environ().iter().map(|e: &OsString| e.to_string_lossy()))
        })
        .map(|game_id| SteamLaunch { game_id })
}

/// The `steam://` URL that starts the shortcut.
pub fn run_url(launch: SteamLaunch) -> String {
    format!("steam://rungameid/{}", launch.game_id)
}

/// Whether Steam itself is running. A `steam://` URL would otherwise cold-start
/// Steam (login screen, minutes of delay) instead of just launching the shortcut.
pub fn is_running() -> bool {
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    sys.processes()
        .values()
        .any(|p| p.name().to_string_lossy().eq_ignore_ascii_case("steam.exe"))
}

/// `steam.exe`, from `HKCU\Software\Valve\Steam\SteamExe`.
pub fn steam_exe() -> Option<PathBuf> {
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Valve\Steam")
        .ok()?;
    let exe: String = key.get_value("SteamExe").ok()?;
    let exe = PathBuf::from(exe.replace('/', "\\"));
    exe.exists().then_some(exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_id_is_read_from_env() {
        let env = ["PATH=C:\\x", "SteamGameId=12345678901234", "Foo=bar"];
        assert_eq!(game_id_from_env(env), Some(12345678901234));
    }

    #[test]
    fn env_names_are_case_insensitive() {
        assert_eq!(game_id_from_env(["steamgameid=42"]), Some(42));
    }

    #[test]
    fn overlay_var_is_a_fallback_source() {
        assert_eq!(game_id_from_env(["SteamOverlayGameId=7"]), Some(7));
    }

    #[test]
    fn missing_zero_or_garbage_yields_none() {
        assert_eq!(game_id_from_env(["PATH=x"]), None);
        assert_eq!(game_id_from_env(["SteamGameId=0"]), None);
        assert_eq!(game_id_from_env(["SteamGameId=abc"]), None);
        assert_eq!(game_id_from_env(Vec::<&str>::new()), None);
    }

    #[test]
    fn run_url_uses_the_game_id() {
        assert_eq!(
            run_url(SteamLaunch { game_id: 99 }),
            "steam://rungameid/99"
        );
    }

    /// Probe against the real machine: start Epic from its Steam shortcut,
    /// then run `cargo test -- --ignored --nocapture print_steam_signals`.
    #[test]
    #[ignore]
    fn print_steam_signals() {
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_environ(UpdateKind::Always),
        );
        for p in sys.processes().values() {
            if !p.name().to_string_lossy().eq_ignore_ascii_case(LAUNCHER_IMAGE) {
                continue;
            }
            println!("pid {} parent {:?}", p.pid(), p.parent());
            println!("  environ entries: {}", p.environ().len());
            for e in p.environ() {
                let s = e.to_string_lossy();
                if s.to_lowercase().starts_with("steam") {
                    println!("  {s}");
                }
            }
        }
        println!("detect_launch: {:?}", detect_launch());
        println!("steam_exe: {:?}", steam_exe());
        let running = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(r"Software\Valve\Steam")
            .and_then(|k| k.get_value::<u32, _>("RunningAppID"));
        println!("RunningAppID: {running:?}");
    }
}
