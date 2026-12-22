//! The account model exposed to the tray, and live-session probing.

use serde::Serialize;
use tauri::AppHandle;

use crate::epic::paths::Generation;
use crate::epic::{ini, logs, paths, registry, store, v2};

/// An account as presented to the UI. Field names are camelCase in JSON.
/// Deliberately does NOT carry the session token, so it can never leak into
/// tooltips, logs or the Tauri bridge.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub account_id: String,
    pub display_name: String,
    pub saved_at: u64,
    pub last_used: Option<u64>,
    /// True if this account owns the launcher's current live session.
    pub is_current: bool,
    /// Switching cannot work until the user logs in to this account again:
    /// Epic rejected the saved session, or there is none for the launcher in
    /// use (accounts saved before Epic replaced its launcher).
    pub needs_login: bool,
}

/// The machine's live Epic session, read-only (safe with the launcher open).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    /// A session exists. `account_id` is `None` if its owner is unknown (no
    /// registry key, or a new-launcher session we cannot fully read).
    LoggedIn { account_id: Option<String> },
    /// The ini exists but holds no usable session (logged out).
    LoggedOut,
    /// No launcher config found at all (never run / not installed).
    NoLauncherData,
}

pub fn live_session() -> SessionState {
    if paths::generation() == Generation::V2 {
        return match v2::open().map(|v2| v2.read()) {
            None => SessionState::NoLauncherData,
            Some(Ok(None)) => SessionState::LoggedOut,
            Some(Ok(Some(s))) => SessionState::LoggedIn { account_id: Some(s.account_id) },
            Some(Err(_)) => SessionState::LoggedIn { account_id: None },
        };
    }
    let Ok(location) = paths::resolve_ini() else {
        return SessionState::NoLauncherData;
    };
    let Ok(file) = ini::load(&location.primary) else {
        return SessionState::NoLauncherData;
    };
    match ini::read_remember_me(&file) {
        Some(remember) if remember.is_valid() => {
            SessionState::LoggedIn { account_id: registry::account_id() }
        }
        _ => SessionState::LoggedOut,
    }
}

/// All saved accounts — the active one first, then most-recently-used. The
/// registry `AccountId` alone is not trusted for "current": it survives a
/// logout, so it only counts while the session ini says "logged in".
pub fn list_accounts(app: &AppHandle) -> Result<Vec<Account>, String> {
    let store = store::AccountStore::load(app);
    let generation = paths::generation();

    let current_id = match live_session() {
        SessionState::LoggedIn { account_id: Some(id) } => Some(id.to_lowercase()),
        _ => None,
    };

    let mut accounts: Vec<Account> = store
        .accounts()
        .iter()
        .map(|a| Account {
            account_id: a.account_id.clone(),
            display_name: a.display_name.clone(),
            saved_at: a.saved_at,
            last_used: a.last_used,
            is_current: current_id.as_deref() == Some(a.account_id.to_lowercase().as_str()),
            needs_login: a.stale
                || match generation {
                    Generation::V1 => a.remember_me_data.len() <= ini::MIN_DATA_LEN,
                    Generation::V2 => a.session_v2.is_none(),
                },
        })
        .collect();

    accounts.sort_by_key(|a| {
        (
            std::cmp::Reverse(a.is_current),
            std::cmp::Reverse(a.last_used.unwrap_or(a.saved_at)),
        )
    });

    Ok(accounts)
}

/// Fill in or update display names from the launcher logs. A game launch
/// writes the account's current Epic name there without touching the session,
/// so neither a switch nor the auto-capture would notice it on its own.
/// Changes names only, never tokens. Returns `true` when the store changed.
/// Old launcher only: the rewrite keeps the name in its own login data, which
/// a capture reads directly.
pub fn refresh_names(app: &AppHandle) -> bool {
    if paths::generation() == Generation::V2 {
        return false;
    }
    // Read the logs before locking: the scan must not delay a switch.
    let names = logs::latest_names();
    if names.is_empty() {
        return false;
    }
    let _guard = store::lock();
    let mut store = store::AccountStore::load(app);
    store.refresh_log_names(&names) && store.save().is_ok()
}

/// Cheap composite key for the tray watcher: the registry account ID plus the
/// session ini's modification time and size. Any external switch, login or
/// logout changes it without hashing the multi-KB token every tick.
///
/// The new launcher does not maintain the registry id; its files are enough.
pub fn watch_key() -> String {
    if paths::generation() == Generation::V2 {
        return v2::stamp();
    }
    let id = registry::account_id().unwrap_or_default().to_lowercase();
    let ini_stamp = paths::resolve_ini()
        .ok()
        .and_then(|loc| std::fs::metadata(&loc.primary).ok())
        .map(|m| format!("{:?}|{}", m.modified().ok(), m.len()))
        .unwrap_or_default();
    format!("{id}|{ini_stamp}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Smoke test against the real machine. Ignored by default (needs Epic).
    /// Run with: cargo test -- --ignored --nocapture print_live_session
    #[test]
    #[ignore]
    fn print_live_session() {
        println!("live session: {:?}", live_session());
        println!("watch key: {}", watch_key());
    }
}
