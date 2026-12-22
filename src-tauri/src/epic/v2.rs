//! The login session of the rewritten Epic Games Launcher ("v2", 0.134+).
//!
//! The session is spread over three places that only make sense together:
//!   - the generic credential [`CREDENTIAL_TARGET`] (refresh token),
//!   - the `prod` entry of `auth\auth.json` (name; also holds the sealed
//!     refresh token when it is too big for the Credential Manager),
//!   - `auth\access-token-prod.dpapi` (access token AND the account id).
//!
//! They are always read and written as one unit: a mix of two accounts could
//! log in the wrong one. Anything incomplete or unrecognised is an error, so
//! callers save nothing and switch nothing. Never log a payload.

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::epic::{paths, store};

const CREDENTIAL_TARGET: &str = "credentials.com.epicgames.eglv2.prod";
const AUTH_FILE: &str = "auth.json";
const ACCESS_FILE: &str = "access-token-prod.dpapi";
const ENVIRONMENT: &str = "prod";
const PAYLOAD_FORMAT: u32 = 1;
/// Distance between the two reads of [`V2::read_stable`].
const STABLE_DELAY: Duration = Duration::from_millis(150);

/// A Credential Manager entry, minus the fields Windows fills in itself.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credential {
    user: Option<String>,
    comment: Option<String>,
    persist: u32,
    /// Base64.
    blob: String,
}

/// Where the refresh token lives. A trait so tests never touch the real one.
pub trait CredentialStore {
    fn read(&self) -> Result<Option<Credential>, String>;
    fn write(&self, credential: &Credential) -> Result<(), String>;
    /// Deleting a missing entry is not an error.
    fn delete(&self) -> Result<(), String>;
}

/// The three parts of a session, as serialized into the account store.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Payload {
    format: u32,
    credential: Option<Credential>,
    auth: Value,
    /// Base64 of the launcher's own DPAPI-sealed file.
    access_token: String,
}

/// A complete session found on this machine. No `Debug`: it carries tokens.
#[derive(Clone, PartialEq)]
pub struct Session {
    pub account_id: String,
    pub display_name: Option<String>,
    /// Opaque to callers; feed it back to [`V2::restore`].
    pub payload: String,
}

pub struct V2<C> {
    auth_dir: PathBuf,
    credentials: C,
}

/// The real launcher data, or `None` when the launcher never ran.
pub fn open() -> Option<V2<WinCredentials>> {
    let auth_dir = paths::v2_auth_dir()?;
    Some(V2 { auth_dir, credentials: WinCredentials })
}

/// Modification stamp of all three session parts for the tray watcher. It has
/// to cover the credential too: the watcher only captures once the stamp rests,
/// and a login that is half written would file one account's token under another.
pub fn stamp() -> String {
    let Some(dir) = paths::v2_auth_dir() else {
        return String::new();
    };
    let file_stamp = |file: &str| {
        std::fs::metadata(dir.join(file))
            .map(|m| format!("{:?}/{}", m.modified().ok(), m.len()))
            .unwrap_or_default()
    };
    let credential_stamp = match WinCredentials.load() {
        Ok(Some((_, last_written))) => format!("{last_written:?}"),
        _ => String::new(),
    };
    format!("{}|{}|{credential_stamp}", file_stamp(AUTH_FILE), file_stamp(ACCESS_FILE))
}

impl<C: CredentialStore> V2<C> {
    /// `Ok(None)` = logged out. `Err` = something is there, but not a session
    /// we fully understand (mid-login, or a format change).
    pub fn read(&self) -> Result<Option<Session>, String> {
        let credential = self.credentials.read()?;
        let auth = self.read_auth()?.remove(ENVIRONMENT);
        let access = read_optional(&self.auth_dir.join(ACCESS_FILE))?;

        // Without the credential the token may be sealed inside auth.json, in
        // a field next to `account_info`.
        let sealed_in_auth = auth
            .as_ref()
            .and_then(Value::as_object)
            .is_some_and(|o| o.keys().any(|k| k != "account_info"));
        if credential.is_none() && !sealed_in_auth {
            return Ok(None);
        }
        let (Some(auth), Some(access)) = (auth, access) else {
            return Err("the launcher's session is incomplete".to_string());
        };
        let display_name = auth
            .pointer("/account_info/display_name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .map(str::to_string);
        let account_id = account_id_from(&access)?;
        let payload = serde_json::to_string(&Payload {
            format: PAYLOAD_FORMAT,
            credential,
            auth,
            access_token: STANDARD.encode(access),
        })
        .map_err(|e| format!("could not serialize the session: {e}"))?;
        Ok(Some(Session { account_id, display_name, payload }))
    }

    /// Like [`read`](Self::read), but for a running launcher: it may be
    /// rewriting the parts right now, so two reads have to agree.
    pub fn read_stable(&self) -> Result<Option<Session>, String> {
        let first = self.read()?;
        std::thread::sleep(STABLE_DELAY);
        if self.read()? == first {
            Ok(first)
        } else {
            Err("the launcher is changing its session right now".to_string())
        }
    }

    /// Replace the live session. The launcher must not be running. If any step
    /// fails, the previous session is put back.
    pub fn restore(&self, payload: &str) -> Result<(), String> {
        let target = parse(payload)?;
        let access = decode(&target.access_token)?;

        let auth_path = self.auth_dir.join(AUTH_FILE);
        let access_path = self.auth_dir.join(ACCESS_FILE);
        let old_auth = read_optional(&auth_path)?;
        let old_access = read_optional(&access_path)?;
        let old_credential = self.credentials.read()?;

        let mut auth = self.read_auth()?;
        auth.insert(ENVIRONMENT.to_string(), target.auth);
        let auth = serde_json::to_vec(&Value::Object(auth))
            .map_err(|e| format!("could not serialize {AUTH_FILE}: {e}"))?;

        let result = self
            .put_credential(target.credential.as_ref())
            .and_then(|_| put_file(&auth_path, Some(&auth)))
            .and_then(|_| put_file(&access_path, Some(&access)));
        let Err(error) = result else {
            return Ok(());
        };

        // Undo every step, even if one of them fails. A file that was never
        // changed is left alone, so it cannot fail a second time.
        let undo_file = |path: &Path, old: Option<Vec<u8>>| match read_optional(path) {
            Ok(now) if now == old => Ok(()),
            _ => put_file(path, old.as_deref()),
        };
        let undone = [
            self.put_credential(old_credential.as_ref()),
            undo_file(&auth_path, old_auth),
            undo_file(&access_path, old_access),
        ];
        Err(match undone.into_iter().find_map(Result::err) {
            None => error,
            Some(undo) => format!("{error}\n{undo}"),
        })
    }

    fn put_credential(&self, credential: Option<&Credential>) -> Result<(), String> {
        match credential {
            Some(credential) => self.credentials.write(credential),
            None => self.credentials.delete(),
        }
    }

    fn read_auth(&self) -> Result<Map<String, Value>, String> {
        let Some(bytes) = read_optional(&self.auth_dir.join(AUTH_FILE))? else {
            return Ok(Map::new());
        };
        serde_json::from_slice(&bytes).map_err(|_| format!("unexpected format of {AUTH_FILE}"))
    }
}

/// Whether `payload` is usable and really belongs to `account_id`.
pub fn check(payload: &str, account_id: &str) -> Result<(), String> {
    let access = decode(&parse(payload)?.access_token)?;
    if account_id_from(&access)?.eq_ignore_ascii_case(account_id) {
        Ok(())
    } else {
        Err("the saved session belongs to another account".to_string())
    }
}

fn parse(payload: &str) -> Result<Payload, String> {
    // serde errors can quote the input, so the detail is dropped on purpose.
    let payload: Payload =
        serde_json::from_str(payload).map_err(|_| "invalid saved session".to_string())?;
    if payload.format != PAYLOAD_FORMAT {
        return Err("the saved session has an unknown format".to_string());
    }
    Ok(payload)
}

fn decode(base64: &str) -> Result<Vec<u8>, String> {
    STANDARD.decode(base64).map_err(|_| "invalid saved session".to_string())
}

/// The account id inside the launcher's sealed access-token file.
fn account_id_from(sealed: &[u8]) -> Result<String, String> {
    #[derive(Deserialize)]
    struct AccessToken {
        account_id: String,
    }
    let plain = store::dpapi_unprotect(sealed, None)?;
    let token: AccessToken = serde_json::from_slice(&plain)
        .map_err(|_| format!("unexpected format of {ACCESS_FILE}"))?;
    let id = token.account_id;
    if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(id)
    } else {
        Err(format!("unexpected account id in {ACCESS_FILE}"))
    }
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("failed to read {}: {e}", path.display())),
    }
}

/// Write atomically, or remove the file for `None`.
fn put_file(path: &Path, bytes: Option<&[u8]>) -> Result<(), String> {
    let result = match bytes {
        Some(bytes) => {
            let tmp = path.with_extension("eqs-tmp");
            let written = std::fs::write(&tmp, bytes).and_then(|_| std::fs::rename(&tmp, path));
            if written.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            written
        }
        None => match std::fs::remove_file(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        },
    };
    result.map_err(|e| format!("failed to write {}: {e}", path.display()))
}

// ---------------------------------------------------------------------------
// Windows Credential Manager via advapi32 (raw FFI, like DPAPI in `store`).
// ---------------------------------------------------------------------------

pub struct WinCredentials;

#[repr(C)]
struct CredentialW {
    flags: u32,
    kind: u32,
    target_name: *mut u16,
    comment: *mut u16,
    last_written: [u32; 2],
    blob_size: u32,
    blob: *mut u8,
    persist: u32,
    attribute_count: u32,
    attributes: *mut core::ffi::c_void,
    target_alias: *mut u16,
    user_name: *mut u16,
}

#[link(name = "advapi32")]
extern "system" {
    fn CredReadW(target: *const u16, kind: u32, flags: u32, out: *mut *mut CredentialW) -> i32;
    fn CredWriteW(credential: *const CredentialW, flags: u32) -> i32;
    fn CredDeleteW(target: *const u16, kind: u32, flags: u32) -> i32;
    fn CredFree(buffer: *mut core::ffi::c_void);
}

const CRED_TYPE_GENERIC: u32 = 1;
const ERROR_NOT_FOUND: i32 = 1168;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// SAFETY: `p` must be null or a NUL-terminated UTF-16 string.
unsafe fn from_wide(p: *const u16) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let mut len = 0;
    while *p.add(len) != 0 {
        len += 1;
    }
    Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, len)))
}

impl WinCredentials {
    /// The credential and the time it was last written (a raw `FILETIME`).
    fn load(&self) -> Result<Option<(Credential, [u32; 2])>, String> {
        let target = wide(CREDENTIAL_TARGET);
        let mut raw: *mut CredentialW = std::ptr::null_mut();
        // SAFETY: `target` is NUL-terminated; on success `raw` points at a
        // buffer that is ours until CredFree.
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut raw) } == 0 {
            let error = std::io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NOT_FOUND) {
                Ok(None)
            } else {
                Err(format!("failed to read the launcher credential: {error}"))
            };
        }
        // SAFETY: see above; everything is copied out before CredFree.
        unsafe {
            let c = &*raw;
            let blob = if c.blob.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(c.blob, c.blob_size as usize).to_vec()
            };
            let credential = Credential {
                user: from_wide(c.user_name),
                comment: from_wide(c.comment),
                persist: c.persist,
                blob: STANDARD.encode(blob),
            };
            // Attributes are not carried over, so do not pretend otherwise.
            let has_attributes = c.attribute_count > 0;
            let last_written = c.last_written;
            CredFree(raw.cast());
            if has_attributes {
                return Err("unexpected format of the launcher credential".to_string());
            }
            Ok(Some((credential, last_written)))
        }
    }
}

impl CredentialStore for WinCredentials {
    fn read(&self) -> Result<Option<Credential>, String> {
        Ok(self.load()?.map(|(credential, _)| credential))
    }

    fn write(&self, credential: &Credential) -> Result<(), String> {
        let mut blob = decode(&credential.blob)?;
        let mut target = wide(CREDENTIAL_TARGET);
        let mut user = credential.user.as_deref().map(wide);
        let mut comment = credential.comment.as_deref().map(wide);
        let raw = CredentialW {
            flags: 0,
            kind: CRED_TYPE_GENERIC,
            target_name: target.as_mut_ptr(),
            comment: comment.as_mut().map_or(std::ptr::null_mut(), |s| s.as_mut_ptr()),
            last_written: [0; 2],
            blob_size: blob.len() as u32,
            blob: blob.as_mut_ptr(),
            persist: credential.persist,
            attribute_count: 0,
            attributes: std::ptr::null_mut(),
            target_alias: std::ptr::null_mut(),
            user_name: user.as_mut().map_or(std::ptr::null_mut(), |s| s.as_mut_ptr()),
        };
        // SAFETY: all pointers refer to buffers that outlive the call.
        if unsafe { CredWriteW(&raw, 0) } == 0 {
            let error = std::io::Error::last_os_error();
            return Err(format!("failed to write the launcher credential: {error}"));
        }
        Ok(())
    }

    fn delete(&self) -> Result<(), String> {
        let target = wide(CREDENTIAL_TARGET);
        // SAFETY: `target` is NUL-terminated.
        if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_NOT_FOUND) {
                return Err(format!("failed to delete the launcher credential: {error}"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    pub(crate) const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    pub(crate) const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[derive(Default)]
    pub(crate) struct Fake(RefCell<Option<Credential>>);

    impl CredentialStore for Fake {
        fn read(&self) -> Result<Option<Credential>, String> {
            Ok(self.0.borrow().clone())
        }
        fn write(&self, c: &Credential) -> Result<(), String> {
            *self.0.borrow_mut() = Some(c.clone());
            Ok(())
        }
        fn delete(&self) -> Result<(), String> {
            *self.0.borrow_mut() = None;
            Ok(())
        }
    }

    fn credential(token: &str) -> Credential {
        Credential {
            user: Some("prod".into()),
            comment: None,
            persist: 3,
            blob: STANDARD.encode(token),
        }
    }

    pub(crate) fn setup() -> (tempfile::TempDir, V2<Fake>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let v2 = V2 { auth_dir: dir.path().to_path_buf(), credentials: Fake::default() };
        (dir, v2)
    }

    /// Put a session on the fake machine, the way the launcher stores it.
    pub(crate) fn login(v2: &V2<Fake>, id: &str, name: &str) {
        v2.credentials.write(&credential(name)).unwrap();
        let auth = json!({ "prod": { "account_info": { "display_name": name } } });
        std::fs::write(v2.auth_dir.join(AUTH_FILE), auth.to_string()).unwrap();
        write_access(v2, id);
    }

    fn write_access(v2: &V2<Fake>, id: &str) {
        let plain = json!({ "account_id": id, "access_token": "secret" }).to_string();
        let sealed = store::dpapi_protect(plain.as_bytes(), None).unwrap();
        std::fs::write(v2.auth_dir.join(ACCESS_FILE), sealed).unwrap();
    }

    pub(crate) fn live(v2: &V2<Fake>) -> Session {
        v2.read().ok().flatten().expect("logged in")
    }

    #[test]
    fn switching_there_and_back_restores_every_part() {
        let (_dir, v2) = setup();
        login(&v2, A, "Anna");
        let a = v2.read_stable().ok().flatten().expect("session");
        assert_eq!((a.account_id.as_str(), a.display_name.as_deref()), (A, Some("Anna")));

        login(&v2, B, "Bert");
        let b = live(&v2);
        v2.restore(&a.payload).expect("restore");
        assert!(live(&v2) == a);
        v2.restore(&b.payload).expect("restore");
        assert!(live(&v2) == b);
    }

    #[test]
    fn logged_out_is_not_an_error() {
        let (_dir, v2) = setup();
        assert!(matches!(v2.read(), Ok(None)));
        std::fs::write(v2.auth_dir.join(AUTH_FILE), "{}").unwrap();
        assert!(matches!(v2.read(), Ok(None)));
    }

    #[test]
    fn incomplete_or_unknown_sessions_are_errors() {
        let (_dir, v2) = setup();
        login(&v2, A, "Anna");
        std::fs::remove_file(v2.auth_dir.join(ACCESS_FILE)).unwrap();
        assert!(v2.read().is_err(), "no access token file");

        std::fs::write(v2.auth_dir.join(ACCESS_FILE), b"garbage").unwrap();
        assert!(v2.read().is_err(), "not DPAPI");

        write_access(&v2, "not-an-account-id");
        assert!(v2.read().is_err(), "implausible id");

        login(&v2, A, "Anna");
        std::fs::write(v2.auth_dir.join(AUTH_FILE), "[1]").unwrap();
        assert!(v2.read().is_err(), "auth.json is not an object");
    }

    #[test]
    fn token_sealed_in_auth_json_needs_no_credential() {
        let (_dir, v2) = setup();
        login(&v2, A, "Anna");
        v2.credentials.delete().unwrap();
        let auth = json!({ "prod": { "account_info": {}, "sealed": "x" } });
        std::fs::write(v2.auth_dir.join(AUTH_FILE), auth.to_string()).unwrap();
        let sealed = live(&v2);

        // Restoring it must also remove the other account's credential.
        login(&v2, B, "Bert");
        v2.restore(&sealed.payload).expect("restore");
        assert!(v2.credentials.0.borrow().is_none());
        assert!(live(&v2) == sealed);
    }

    #[test]
    fn other_environments_in_auth_json_survive() {
        let (_dir, v2) = setup();
        login(&v2, A, "Anna");
        let a = live(&v2);
        std::fs::write(v2.auth_dir.join(AUTH_FILE), r#"{"stage":{"k":1}}"#).unwrap();
        v2.restore(&a.payload).expect("restore");
        assert_eq!(v2.read_auth().unwrap()["stage"], json!({ "k": 1 }));
    }

    #[test]
    fn failed_restore_puts_the_old_session_back() {
        let (_dir, v2) = setup();
        login(&v2, B, "Bert");
        let b = live(&v2);
        login(&v2, A, "Anna");
        let a = live(&v2);

        // A directory in the temp file's place makes the LAST write fail.
        let blocker = v2.auth_dir.join(ACCESS_FILE).with_extension("eqs-tmp");
        std::fs::create_dir(blocker).unwrap();
        assert!(v2.restore(&b.payload).is_err());
        assert!(live(&v2) == a);
    }

    #[test]
    fn check_rejects_foreign_and_unknown_payloads() {
        let (_dir, v2) = setup();
        login(&v2, A, "Anna");
        let payload = live(&v2).payload;
        assert!(check(&payload, &A.to_uppercase()).is_ok());
        assert!(check(&payload, B).is_err());
        assert!(check("{}", A).is_err());
        assert!(check(&payload.replace("\"format\":1", "\"format\":2"), A).is_err());
    }

    /// Smoke test against the real machine. Ignored by default (needs Epic).
    #[test]
    #[ignore]
    fn print_live_v2_session() {
        println!("generation: {:?}, exe: {:?}", paths::generation(), paths::launcher_exe());
        println!("stamp: {}", stamp());
        match open().map(|v2| v2.read_stable()) {
            None => println!("no v2 launcher data"),
            Some(Err(e)) => println!("unreadable: {e}"),
            Some(Ok(None)) => println!("logged out"),
            Some(Ok(Some(s))) => println!(
                "logged in: {}..., name known: {}, check: {:?}",
                &s.account_id[..4],
                s.display_name.is_some(),
                check(&s.payload, &s.account_id)
            ),
        }
    }
}
