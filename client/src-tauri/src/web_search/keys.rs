//! Per-profile search keys. No keys are returned to the renderer, injected in skills,
//! read from agent environments or sent through the market.
use super::*;
use std::collections::BTreeMap;

type Keys = BTreeMap<String, String>;
const KEYED: &[Source] = &[
    Source::Brave,
    Source::Tavily,
    Source::Firecrawl,
    Source::Jina,
    Source::GithubCode,
];
const READ_ERROR: &str = "Cannot read local search credentials";
const SAVE_ERROR: &str = "Cannot save local search credentials";

fn valid(name: &str, key: &str) -> bool {
    KEYED.iter().any(|s| s.name() == name)
        && (1..=4096).contains(&key.len())
        && key.bytes().all(|b| b.is_ascii_graphic())
}

// User-scoped DPAPI. Do not fall back to plaintext on a decryption or protection error.
#[cfg(windows)]
fn protect(bytes: &[u8], encrypt: bool) -> Result<Vec<u8>, String> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    };
    let error = if encrypt { SAVE_ERROR } else { READ_ERROR };
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len().try_into().map_err(|_| error)?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    // SAFETY: input stays live until the synchronous call returns. DPAPI allocates
    // the result with LocalAlloc. Copy it once and release it with LocalFree.
    unsafe {
        let ok = if encrypt {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 || out.pbData.is_null() {
            return Err(error.into());
        }
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData.cast());
        Ok(bytes)
    }
}

#[cfg(windows)]
const KEY_FILE: &str = "search-keys.bin";
#[cfg(not(windows))]
const KEY_FILE: &str = "search-keys.json";

fn read(config: &Path) -> Result<Keys, String> {
    use std::io::Read;
    let path = config.with_file_name(KEY_FILE);
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Keys::new()),
        Err(_) => return Err(READ_ERROR.into()),
    };
    let mut raw = Vec::new();
    file.take(65536)
        .read_to_end(&mut raw)
        .map_err(|_| READ_ERROR)?;
    #[cfg(windows)]
    let raw = protect(&raw, false)?;
    let keys: Keys = serde_json::from_slice(&raw).map_err(|_| READ_ERROR)?;
    if !keys.iter().all(|(name, key)| valid(name, key)) {
        return Err(READ_ERROR.into());
    }
    Ok(keys)
}

fn update(config: &Path, changes: BTreeMap<String, Option<String>>) -> Result<Keys, String> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().map_err(|_| SAVE_ERROR)?;
    let mut keys = read(config)?;
    for (name, value) in changes {
        if !KEYED.iter().any(|s| s.name() == name) {
            return Err("Unknown search source".into());
        }
        if let Some(value) = value {
            let value = value.trim();
            if !valid(&name, value) {
                return Err("Invalid search key".into());
            }
            keys.insert(name, value.into());
        } else {
            keys.remove(&name);
        }
    }
    let path = config.with_file_name(KEY_FILE);
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().ok_or(SAVE_ERROR)?)
        .map_err(|_| SAVE_ERROR)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|_| SAVE_ERROR)?;
    }
    let raw = serde_json::to_vec(&keys).map_err(|_| SAVE_ERROR)?;
    #[cfg(windows)]
    let raw = protect(&raw, true)?;
    temp.write_all(&raw).map_err(|_| SAVE_ERROR)?;
    temp.as_file().sync_all().map_err(|_| SAVE_ERROR)?;
    temp.persist(path).map_err(|_| SAVE_ERROR)?;
    Ok(keys)
}

pub(super) fn for_source(source: Source) -> Result<String, String> {
    read(&crate::config::default_config_path())?
        .remove(source.name())
        .ok_or_else(|| {
            format!(
                "Configure {} under Web Search > Search sources",
                source.name()
            )
        })
}

fn status(keys: &Keys) -> BTreeMap<&'static str, bool> {
    KEYED
        .iter()
        .map(|s| (s.name(), keys.contains_key(s.name())))
        .collect()
}

pub(super) fn configured() -> Result<Vec<String>, String> {
    Ok(read(&crate::config::default_config_path())?
        .into_keys()
        .collect())
}

#[tauri::command]
pub(crate) fn search_key_status(
    state: tauri::State<'_, crate::AppState>,
) -> Result<BTreeMap<&'static str, bool>, String> {
    read(&state.config_path).map(|keys| status(&keys))
}

#[tauri::command]
pub(crate) fn save_search_keys(
    state: tauri::State<'_, crate::AppState>,
    changes: BTreeMap<String, Option<String>>,
) -> Result<BTreeMap<&'static str, bool>, String> {
    update(&state.config_path, changes).map(|keys| status(&keys))
}

#[cfg(test)]
#[test]
fn search_keys_are_profile_scoped_write_only_and_patchable() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("client.json");
    let edit = |name: &str, value: Option<&str>| {
        update(
            &cfg,
            BTreeMap::from([(name.to_owned(), value.map(str::to_owned))]),
        )
    };
    assert!(read(&cfg).unwrap().is_empty());
    assert!(edit("Exa", Some("wrong")).is_err());
    assert!(edit("Brave", Some("line\nbreak")).is_err());
    let saved = edit("Brave", Some("mock-key")).unwrap();
    assert!(status(&saved)["Brave"]);
    let file = cfg.with_file_name(KEY_FILE);
    #[cfg(windows)]
    assert!(
        !std::fs::read(&file)
            .unwrap()
            .windows(8)
            .any(|w| w == b"mock-key")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert!(!json!(status(&saved)).to_string().contains("mock-key"));
    edit("Tavily", Some("mock-2")).unwrap();
    edit("Brave", None).unwrap();
    let saved = read(&cfg).unwrap();
    assert!(!status(&saved)["Brave"] && status(&saved)["Tavily"]);
    assert!(
        read(&dir.path().join("other/client.json"))
            .unwrap()
            .is_empty()
    );
    assert!(!cfg.exists());
    std::fs::write(cfg.with_file_name(KEY_FILE), b"bad").unwrap();
    assert!(edit("Jina", Some("replace")).is_err());
}
