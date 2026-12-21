//! Read-only extraction of the reference Windows WebView2 preferences.
//!
//! LevelDB requires a writable directory even for reads. We therefore open a
//! verified temporary snapshot, never the user's live WebView2 directory.
use anyhow::{bail, Context, Result};
#[cfg(any(windows, test))]
use ring::digest::{Context as DigestContext, SHA256};
#[cfg(any(windows, test))]
use rusty_leveldb::{LdbIterator, Options, DB};
#[cfg(any(windows, test))]
use std::{collections::BTreeMap, io::Read, time::SystemTime};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[cfg(any(windows, test))]
const ORIGINS: &[&str] = &[
    "http://tauri.localhost",
    "https://tauri.localhost",
    "http://localhost:1420",
];
const GROUP_KEY: &str = "session-group-collapsed-ids";

#[derive(Debug, Clone, Default)]
pub struct LegacyPreferences {
    pub origin: String,
    pub profiles: Option<String>,
    pub collapsed_groups: Option<String>,
    pub recovery: Option<String>,
}

/// Parsed import preview. Applying it merges into SQLite without replacing
/// existing profiles or uncollapsing existing groups.
pub struct ImportPreview {
    pub origin: String,
    pub profiles: Option<crate::profiles::Profiles>,
    pub collapsed_groups: Option<std::collections::BTreeSet<i64>>,
    pub recovery: Option<String>,
}

impl LegacyPreferences {
    pub fn preview(self) -> Result<ImportPreview> {
        let profiles = self
            .profiles
            .map(|raw| -> Result<crate::profiles::Profiles> {
                let value: serde_json::Value =
                    serde_json::from_str(&raw).context("Invalid original terminal profiles")?;
                let mut profiles = if let Some(array) = value.as_array() {
                    let mut seeded = crate::profiles::Profiles::seeds();
                    for item in array {
                        let mut item = item.clone();
                        let object = item.as_object_mut().context("Invalid legacy profile")?;
                        object
                            .entry("defaultWorkingDirectory")
                            .or_insert_with(|| "".into());
                        let profile: crate::profiles::Profile =
                            serde_json::from_value(item).context("Invalid legacy profile")?;
                        seeded.profiles.push(profile);
                    }
                    seeded
                } else {
                    serde_json::from_value(value).context("Invalid original terminal profiles")?
                };
                for profile in &mut profiles.profiles {
                    profile.name = profile.name.trim().into();
                    profile.program = profile.program.trim().into();
                    profile.args = profile.args.trim().into();
                    profile.cwd = profile.cwd.trim().into();
                }
                profiles
                    .validate()
                    .context("Original terminal profiles cannot be imported safely")?;
                Ok(profiles)
            })
            .transpose()?;
        let collapsed_groups = self
            .collapsed_groups
            .map(|raw| serde_json::from_str(&raw).context("Invalid original collapsed groups"))
            .transpose()?;
        Ok(ImportPreview {
            origin: self.origin,
            profiles,
            collapsed_groups,
            recovery: self.recovery,
        })
    }
}

impl ImportPreview {
    pub fn apply(
        &self,
        store: &crate::session_store::SessionStore,
        use_imported_default: bool,
    ) -> Result<(crate::profiles::Profiles, std::collections::BTreeSet<i64>)> {
        let profile_raw = store
            .get_setting(crate::profiles::KEY)
            .map_err(anyhow::Error::msg)?;
        let groups_raw = store
            .get_setting(crate::session_groups::COLLAPSED_KEY)
            .map_err(anyhow::Error::msg)?;
        let mut profiles = match &profile_raw {
            Some(raw) => {
                let p: crate::profiles::Profiles =
                    serde_json::from_str(raw).context("Invalid native profiles")?;
                p.validate()?;
                p
            }
            None => self
                .profiles
                .clone()
                .unwrap_or_else(crate::profiles::Profiles::seeds),
        };
        if let Some(imported) = &self.profiles {
            if profile_raw.is_some() {
                for candidate in &imported.profiles {
                    match profiles.profiles.iter().find(|p| p.id == candidate.id) {
                        Some(existing) if existing != candidate => bail!(
                            "Profile ID conflict: {}. Existing data was retained.",
                            candidate.id
                        ),
                        Some(_) => {}
                        None => profiles.profiles.push(candidate.clone()),
                    }
                }
            }
            if use_imported_default {
                profiles.default_id = imported.default_id.clone();
            }
        }
        profiles.validate()?;
        let mut groups: std::collections::BTreeSet<i64> = match &groups_raw {
            Some(raw) => serde_json::from_str(raw).context("Invalid native collapsed groups")?,
            None => Default::default(),
        };
        if let Some(imported) = &self.collapsed_groups {
            groups.extend(imported);
        }
        let profile_json = serde_json::to_string(&profiles)?;
        let groups_json = serde_json::to_string(&groups)?;
        let mut changes = Vec::new();
        if self.profiles.is_some() {
            changes.push((
                crate::profiles::KEY,
                profile_raw.as_deref(),
                profile_json.as_str(),
            ));
        }
        if self.collapsed_groups.is_some() {
            changes.push((
                crate::session_groups::COLLAPSED_KEY,
                groups_raw.as_deref(),
                groups_json.as_str(),
            ));
        }
        store
            .compare_and_set_settings(&changes)
            .map_err(anyhow::Error::msg)?;
        Ok((profiles, groups))
    }
}

#[cfg(windows)]
pub fn reference_storage_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|root| {
        PathBuf::from(root).join("jrmdev.xxterm/EBWebView/Default/Local Storage/leveldb")
    })
}

#[cfg(target_os = "linux")]
pub fn reference_storage_path() -> Option<PathBuf> {
    dirs::data_local_dir().map(|root| root.join("jrmdev.xxterm"))
}

#[cfg(target_os = "macos")]
pub fn reference_storage_path() -> Option<PathBuf> {
    dirs::home_dir().map(|root| root.join("Library/WebKit"))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn reference_storage_path() -> Option<PathBuf> {
    None
}

#[cfg(any(windows, test))]
fn relevant_file(name: &str) -> bool {
    name == "CURRENT"
        || name.starts_with("MANIFEST-")
        || [".log", ".ldb", ".sst"].iter().any(|suffix| {
            name.strip_suffix(suffix)
                .is_some_and(|stem| !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()))
        })
}

#[cfg(any(windows, test))]
fn inventory(path: &Path) -> Result<BTreeMap<String, (u64, SystemTime)>> {
    let mut result = BTreeMap::new();
    let mut total = 0u64;
    for entry in fs::read_dir(path).context("Cannot inspect original WebView2 storage")? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !relevant_file(&name) {
            continue;
        }
        let meta = fs::symlink_metadata(entry.path())?;
        if !meta.file_type().is_file() {
            bail!("WebView2 storage contains a non-file database entry");
        }
        total = total
            .checked_add(meta.len())
            .context("WebView2 storage is too large")?;
        result.insert(name, (meta.len(), meta.modified()?));
    }
    if !result.contains_key("CURRENT") || !result.keys().any(|n| n.starts_with("MANIFEST-")) {
        bail!("WebView2 database is incomplete");
    }
    if result.len() > 2048 || total > 512 * 1024 * 1024 {
        bail!("WebView2 database exceeds the migration size limit");
    }
    Ok(result)
}

#[cfg(any(windows, test))]
fn hash(path: &Path) -> Result<Vec<u8>> {
    let mut file = fs::File::open(path)?;
    let mut digest = DigestContext::new(&SHA256);
    let mut buffer = [0; 65536];
    loop {
        let size = file.read(&mut buffer)?;
        if size == 0 {
            break;
        }
        digest.update(&buffer[..size]);
    }
    Ok(digest.finish().as_ref().to_vec())
}

#[cfg(any(windows, test))]
fn snapshot(source: &Path, target: &Path) -> Result<()> {
    let before = inventory(source)?;
    for name in before.keys() {
        fs::copy(source.join(name), target.join(name))
            .context("Cannot copy WebView2 storage for migration")?;
    }
    if inventory(source)? != before {
        bail!("Original WebView2 storage changed during migration; close xxterm and retry");
    }
    for name in before.keys() {
        if hash(&source.join(name))? != hash(&target.join(name))? {
            bail!("Original WebView2 storage changed during migration; close xxterm and retry");
        }
    }
    if inventory(source)? != before {
        bail!("Original WebView2 storage changed during migration; close xxterm and retry");
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn decode_text(bytes: &[u8]) -> Result<String> {
    let Some((&encoding, data)) = bytes.split_first() else {
        bail!("Empty WebView2 string encoding");
    };
    match encoding {
        0 if data.len() % 2 == 0 => {
            let utf16: Vec<_> = data
                .chunks_exact(2)
                .map(|p| u16::from_le_bytes([p[0], p[1]]))
                .collect();
            String::from_utf16(&utf16).context("Invalid UTF-16 in WebView2 storage")
        }
        1 => Ok(data.iter().map(|&b| char::from(b)).collect()),
        _ => bail!("Unsupported WebView2 string encoding"),
    }
}

#[cfg(any(windows, test))]
fn preference_key<'a>(key: &'a [u8], profile_key: &str) -> Option<(&'a str, bool)> {
    let rest = key.strip_prefix(b"_")?;
    let separator = rest.iter().position(|&b| b == 0)?;
    let origin = std::str::from_utf8(&rest[..separator]).ok()?;
    if !ORIGINS.contains(&origin) {
        return None;
    }
    let name = decode_text(&rest[separator + 1..]).ok()?;
    if name == profile_key {
        Some((origin, true))
    } else if name == GROUP_KEY {
        Some((origin, false))
    } else {
        None
    }
}

#[cfg(any(windows, test))]
fn read_varint(data: &[u8], offset: &mut usize) -> Result<usize> {
    let mut value = 0u32;
    for shift in (0..35).step_by(7) {
        let byte = *data.get(*offset).context("Truncated journal varint")?;
        *offset += 1;
        if shift == 28 && byte > 15 {
            bail!("Oversized journal varint");
        }
        value |= u32::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return Ok(value as usize);
        }
    }
    bail!("Oversized journal varint")
}

#[cfg(any(windows, test))]
fn take_bytes<'a>(data: &'a [u8], offset: &mut usize, length: usize) -> Result<&'a [u8]> {
    let end = offset
        .checked_add(length)
        .context("Journal length overflow")?;
    let bytes = data.get(*offset..end).context("Truncated journal record")?;
    *offset = end;
    Ok(bytes)
}

/// Recover only a narrowly recognizable journal form. A candidate is a
/// checksum-verified sequence beginning at sequence 1, ending at a reset or
/// EOF; it is not asserted to be the live database state.
#[cfg(any(windows, test))]
fn recover_from_offset(
    bytes: &[u8],
    mut offset: usize,
    profile_key: &str,
) -> Result<Vec<LegacyPreferences>> {
    let mut next_sequence = 1u64;
    let mut run = 0usize;
    let mut candidates = Vec::new();
    let mut current: BTreeMap<String, LegacyPreferences> = BTreeMap::new();
    while offset < bytes.len() {
        let header = bytes
            .get(offset..offset + 7)
            .context("Truncated journal header")?;
        let checksum = u32::from_le_bytes(header[..4].try_into()?);
        let length = u16::from_le_bytes(header[4..6].try_into()?) as usize;
        if header[6] != 1 {
            bail!("Recovery requires complete unfragmented journal records");
        }
        let mut cursor = offset + 7;
        let payload = take_bytes(bytes, &mut cursor, length)?;
        let calculated = crc32c::crc32c_append(crc32c::crc32c(&header[6..7]), payload);
        let masked = calculated.rotate_right(15).wrapping_add(0xa282ead8);
        if checksum != masked {
            bail!("Journal checksum mismatch");
        }
        if payload.len() < 12 {
            bail!("Truncated journal batch");
        }
        let sequence = u64::from_le_bytes(payload[..8].try_into()?);
        let count = u32::from_le_bytes(payload[8..12].try_into()?) as usize;
        if sequence == 1 && (run == 0 || next_sequence != 1) {
            candidates.extend(std::mem::take(&mut current).into_values());
            run += 1;
            if run > 64 {
                bail!("Too many journal recovery candidates");
            }
            next_sequence = 1;
        }
        if run == 0 || sequence != next_sequence || count > payload.len() {
            bail!("Journal sequence is incomplete or ambiguous");
        }
        let mut position = 12;
        for _ in 0..count {
            let kind = *payload
                .get(position)
                .context("Truncated journal operation")?;
            position += 1;
            let key_len = read_varint(payload, &mut position)?;
            let key = take_bytes(payload, &mut position, key_len)?;
            let value = match kind {
                0 => None,
                1 => {
                    let value_len = read_varint(payload, &mut position)?;
                    Some(take_bytes(payload, &mut position, value_len)?)
                }
                _ => bail!("Unknown journal operation"),
            };
            if let Some((origin, is_profile)) = preference_key(key, profile_key) {
                let entry = current
                    .entry(origin.to_owned())
                    .or_insert_with(|| LegacyPreferences {
                        origin: origin.to_owned(),
                        recovery: Some(format!("Recovered journal sequence {run}")),
                        ..Default::default()
                    });
                let decoded = value.map(decode_text).transpose()?;
                if is_profile {
                    entry.profiles = decoded;
                } else {
                    entry.collapsed_groups = decoded;
                }
            }
        }
        if position != payload.len() {
            bail!("Journal batch contains unexpected data");
        }
        next_sequence = sequence
            .checked_add(count as u64)
            .context("Journal sequence overflow")?;
        offset = cursor;
    }
    candidates.extend(current.into_values());
    candidates.retain(|entry| entry.profiles.is_some() || entry.collapsed_groups.is_some());
    Ok(candidates)
}

#[cfg(any(windows, test))]
fn recover_gapped_journal(
    snapshot: &Path,
    log_name: &str,
    profile_key: &str,
) -> Result<Vec<LegacyPreferences>> {
    let names = inventory(snapshot)?;
    if names.keys().filter(|n| n.ends_with(".log")).count() != 1
        || names
            .keys()
            .any(|n| n.ends_with(".ldb") || n.ends_with(".sst"))
    {
        bail!("Gap recovery requires a single journal with no table files");
    }
    let bytes = fs::read(snapshot.join(log_name))?;
    // Limit this initial implementation to one physical LevelDB log block.
    if bytes.len() > 32768 {
        bail!("Gapped journal is too large for safe recovery");
    }
    let first = bytes
        .iter()
        .position(|&b| b != 0)
        .context("Empty gapped journal")?;
    let mut matches = Vec::new();
    for offset in first.saturating_sub(6)..=first {
        if let Ok(candidate) = recover_from_offset(&bytes, offset, profile_key) {
            if !candidate.is_empty() {
                matches.push(candidate);
            }
        }
    }
    if matches.len() != 1 {
        bail!("Journal recovery is incomplete or ambiguous");
    }
    Ok(matches.pop().unwrap())
}

/// Scans only the known app origins and two preference keys; other values are ignored.
pub fn scan(source: &Path, platform: &str) -> Result<Vec<LegacyPreferences>> {
    if source.is_file() {
        return scan_webkit_sqlite(source, platform);
    }
    #[cfg(not(windows))]
    {
        return scan_webkit_tree(source, platform);
    }
    #[cfg(windows)]
    {
        scan_windows_leveldb(source, platform)
    }
}

#[cfg(any(windows, test))]
fn scan_windows_leveldb(source: &Path, platform: &str) -> Result<Vec<LegacyPreferences>> {
    let temporary = tempfile::tempdir().context("Cannot create migration snapshot")?;
    snapshot(source, temporary.path())?;
    let profile_key = format!("xxterm.terminalProfiles.{platform}.v1");
    for name in inventory(temporary.path())?
        .keys()
        .filter(|name| name.ends_with(".log"))
    {
        let bytes = fs::read(temporary.path().join(name))?;
        if bytes.len() >= 7 && bytes[..7] == [0; 7] && bytes[7..].iter().any(|&b| b != 0) {
            return recover_gapped_journal(temporary.path(), name, &profile_key);
        }
    }
    let options = Options {
        create_if_missing: false,
        paranoid_checks: true,
        ..Options::default()
    };
    let mut db = DB::open(temporary.path(), options)
        .map_err(|e| anyhow::anyhow!("Cannot read WebView2 snapshot: {e}"))?;
    let mut iter = db
        .new_iter()
        .map_err(|e| anyhow::anyhow!("Cannot inspect WebView2 snapshot: {e}"))?;
    let mut found: BTreeMap<String, LegacyPreferences> = BTreeMap::new();
    while let Some((key, value)) = iter.next() {
        let Some((origin, is_profile)) = preference_key(&key, &profile_key) else {
            continue;
        };
        let decoded = decode_text(&value)?;
        let entry = found
            .entry(origin.to_owned())
            .or_insert_with(|| LegacyPreferences {
                origin: origin.to_owned(),
                ..Default::default()
            });
        if is_profile {
            entry.profiles = Some(decoded);
        } else {
            entry.collapsed_groups = Some(decoded);
        }
    }
    Ok(found.into_values().collect())
}

fn decode_webkit_value(value: rusqlite::types::Value) -> Result<String> {
    match value {
        rusqlite::types::Value::Text(text) => Ok(text),
        rusqlite::types::Value::Blob(bytes) => {
            // WebKit/Chromium have stored localStorage strings as UTF-16LE
            // blobs. ASCII UTF-16LE is technically valid UTF-8 because its
            // zero bytes are allowed, so detect the characteristic NUL lane
            // before attempting UTF-8 decoding.
            if bytes.len() % 2 == 0
                && bytes.chunks_exact(2).filter(|pair| pair[1] == 0).count() > bytes.len() / 4
            {
                let words: Vec<_> = bytes
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                    .collect();
                return String::from_utf16(&words)
                    .context("Invalid UTF-16 WebKit localStorage value");
            }
            if let Ok(text) = std::str::from_utf8(&bytes) {
                return Ok(text.to_owned());
            }
            if bytes.len() % 2 == 0 {
                let words: Vec<_> = bytes
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                    .collect();
                return String::from_utf16(&words)
                    .context("Invalid UTF-16 WebKit localStorage value");
            }
            bail!("Unsupported WebKit localStorage value encoding")
        }
        _ => bail!("Unexpected WebKit localStorage value type"),
    }
}

fn scan_webkit_sqlite(source: &Path, platform: &str) -> Result<Vec<LegacyPreferences>> {
    use rusqlite::OpenFlags;
    let metadata =
        fs::symlink_metadata(source).context("Cannot inspect WebKit localStorage database")?;
    if !metadata.file_type().is_file() || metadata.len() > 512 * 1024 * 1024 {
        bail!(
            "WebKit localStorage database is not a regular file or exceeds the migration size limit"
        );
    }
    let source_db = rusqlite::Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .context("Cannot open WebKit localStorage database read-only")?;
    source_db.busy_timeout(std::time::Duration::from_secs(2))?;
    let snapshot_dir = tempfile::tempdir().context("Cannot create WebKit storage snapshot")?;
    let snapshot_path = snapshot_dir.path().join("localstorage.sqlite3");
    let mut db = rusqlite::Connection::open_with_flags(
        &snapshot_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )?;
    {
        let backup = rusqlite::backup::Backup::new(&source_db, &mut db)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match backup
                .step(16)
                .context("Cannot snapshot WebKit localStorage database")?
            {
                rusqlite::backup::StepResult::Done => break,
                rusqlite::backup::StepResult::More
                | rusqlite::backup::StepResult::Busy
                | rusqlite::backup::StepResult::Locked => {
                    if std::time::Instant::now() >= deadline {
                        bail!("WebKit localStorage snapshot timed out; close xxterm and retry");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                _ => bail!("Unexpected WebKit localStorage snapshot state"),
            }
        }
    }
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='ItemTable')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(Vec::new());
    }
    let profile_key = format!("xxterm.terminalProfiles.{platform}.v1");
    let mut prefs = LegacyPreferences {
        origin: format!("WebKit localStorage ({})", source.display()),
        ..Default::default()
    };
    let mut statement = db.prepare("SELECT key, value FROM ItemTable WHERE key IN (?1, ?2)")?;
    let rows = statement.query_map([profile_key, GROUP_KEY.to_owned()], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, rusqlite::types::Value>(1)?,
        ))
    })?;
    for row in rows {
        let (key, value) = row?;
        let decoded = decode_webkit_value(value)?;
        if key.starts_with("xxterm.terminalProfiles.") {
            prefs.profiles = Some(decoded);
        } else if key == GROUP_KEY {
            prefs.collapsed_groups = Some(decoded);
        }
    }
    if prefs.profiles.is_some() || prefs.collapsed_groups.is_some() {
        Ok(vec![prefs])
    } else {
        Ok(Vec::new())
    }
}

#[cfg(not(windows))]
fn scan_webkit_tree(root: &Path, platform: &str) -> Result<Vec<LegacyPreferences>> {
    let root_meta =
        fs::symlink_metadata(root).context("Cannot inspect WebKit storage directory")?;
    if !root_meta.file_type().is_dir() {
        bail!("WebKit storage location is not a directory");
    }
    let mut stack = vec![root.to_owned()];
    let mut found = Vec::new();
    let mut visited = 0usize;
    while let Some(path) = stack.pop() {
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > 100_000 {
                bail!("WebKit storage directory exceeds the scan limit");
            }
            let file_type = match entry.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file()
                && (path
                    .extension()
                    .is_some_and(|e| e == "sqlite3" || e == "localstorage")
                    || path
                        .file_name()
                        .is_some_and(|n| n == "localstorage.sqlite3"))
            {
                found.extend(scan_webkit_sqlite(&path, platform)?);
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn recovery_record(value: &[u8]) -> Vec<u8> {
        let key = b"_http://tauri.localhost\0\x01session-group-collapsed-ids";
        let mut batch = Vec::new();
        batch.extend(1u64.to_le_bytes());
        batch.extend(1u32.to_le_bytes());
        batch.push(1);
        batch.push(key.len() as u8);
        batch.extend(key);
        batch.push(value.len() as u8);
        batch.extend(value);
        let checksum = crc32c::crc32c_append(crc32c::crc32c(&[1]), &batch)
            .rotate_right(15)
            .wrapping_add(0xa282ead8);
        let mut result = checksum.to_le_bytes().to_vec();
        result.extend((batch.len() as u16).to_le_bytes());
        result.push(1);
        result.extend(batch);
        result
    }

    #[test]
    fn gapped_journal_offers_separate_verified_historical_candidates() {
        let source = tempfile::tempdir().unwrap();
        drop(DB::open(source.path(), Options::default()).unwrap());
        let log = fs::read_dir(source.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "log"))
            .unwrap();
        let mut bytes = vec![0; 41];
        bytes.extend(recovery_record(b"\x01[3]"));
        bytes.extend(recovery_record(b"\x01[5]"));
        fs::write(&log, &bytes).unwrap();
        let result = scan_windows_leveldb(source.path(), "windows").unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].collapsed_groups.as_deref(), Some("[3]"));
        assert_eq!(result[1].collapsed_groups.as_deref(), Some("[5]"));
        assert!(result.iter().all(|entry| entry.recovery.is_some()));
        assert_eq!(fs::read(&log).unwrap(), bytes);
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(log, bytes).unwrap();
        assert!(scan_windows_leveldb(source.path(), "windows").is_err());
    }
    #[test]
    fn reads_only_known_keys_from_a_snapshot() {
        let source = tempfile::tempdir().unwrap();
        let mut db = DB::open(source.path(), Options::default()).unwrap();
        db.put(
            b"_http://tauri.localhost\0\x01session-group-collapsed-ids",
            b"\x01[3,5]",
        )
        .unwrap();
        db.put(
            b"_http://unrelated.example\0\x01session-group-collapsed-ids",
            b"\x01[99]",
        )
        .unwrap();
        db.flush().unwrap();
        drop(db);
        let before = inventory(source.path()).unwrap();
        let result = scan_windows_leveldb(source.path(), "windows").unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].collapsed_groups.as_deref(), Some("[3,5]"));
        assert_eq!(inventory(source.path()).unwrap(), before);
    }
    #[test]
    fn rejects_damaged_journal_with_a_leading_gap() {
        let source = tempfile::tempdir().unwrap();
        let mut db = DB::open(source.path(), Options::default()).unwrap();
        db.put(
            b"_http://tauri.localhost\0\x01session-group-collapsed-ids",
            b"\x01[3]",
        )
        .unwrap();
        drop(db);
        let log = fs::read_dir(source.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "log"))
            .unwrap();
        let mut bytes = fs::read(&log).unwrap();
        assert!(bytes.len() > 7);
        bytes[..7].fill(0);
        fs::write(log, bytes).unwrap();
        assert!(scan_windows_leveldb(source.path(), "windows").is_err());
    }
    #[test]
    fn decodes_chromium_string_encodings() {
        assert_eq!(decode_text(&[1, 0xe9]).unwrap(), "é");
        assert_eq!(decode_text(&[0, 0x3d, 0xd8, 0x00, 0xde]).unwrap(), "😀");
        assert!(decode_text(&[0, 1]).is_err());
    }
    #[test]
    fn imports_into_sqlite_without_overwriting_conflicts() {
        let store = crate::session_store::SessionStore::in_memory().unwrap();
        let mut original = crate::profiles::Profiles::seeds();
        let mut custom = original.default_profile().clone();
        custom.id = "custom".into();
        custom.name = "Custom".into();
        original.profiles.push(custom.clone());
        original.default_id = custom.id.clone();
        let preview = LegacyPreferences {
            origin: "http://tauri.localhost".into(),
            profiles: Some(serde_json::to_string(&original).unwrap()),
            collapsed_groups: Some("[3,5]".into()),
            ..Default::default()
        }
        .preview()
        .unwrap();
        let (saved, groups) = preview.apply(&store, false).unwrap();
        assert_eq!(saved, original);
        assert_eq!(groups, std::collections::BTreeSet::from([3, 5]));
        assert_eq!(crate::profiles::Profiles::load(&store).unwrap(), original);
        let mut conflicting = original.clone();
        conflicting.profiles.last_mut().unwrap().program = "different".into();
        let conflicting = LegacyPreferences {
            origin: "test".into(),
            profiles: Some(serde_json::to_string(&conflicting).unwrap()),
            collapsed_groups: Some("[42]".into()),
            ..Default::default()
        }
        .preview()
        .unwrap();
        assert!(conflicting.apply(&store, true).is_err());
        assert_eq!(crate::profiles::Profiles::load(&store).unwrap(), original);
        assert_eq!(
            crate::session_groups::load_collapsed(&store).unwrap(),
            groups
        );
    }
    #[test]
    fn legacy_profile_array_is_combined_with_builtins() {
        let platform = crate::profiles::platform();
        let raw = format!(
            r#"[{{"id":"custom","name":" test ","program":" shell ","args":" --x ","platform":"{platform}"}}]"#
        );
        let preview = LegacyPreferences {
            origin: "test".into(),
            profiles: Some(raw),
            collapsed_groups: None,
            ..Default::default()
        }
        .preview()
        .unwrap();
        let profiles = preview.profiles.unwrap();
        assert_eq!(profiles.profiles.last().unwrap().name, "test");
        assert_eq!(profiles.profiles.last().unwrap().cwd, "");
    }
    #[test]
    fn compare_and_set_is_atomic() {
        let store = crate::session_store::SessionStore::in_memory().unwrap();
        store.set_setting("a", "one").unwrap();
        store.set_setting("b", "changed").unwrap();
        assert!(store
            .compare_and_set_settings(&[("a", Some("one"), "new"), ("b", Some("old"), "new")])
            .is_err());
        assert_eq!(store.get_setting("a").unwrap().as_deref(), Some("one"));
    }

    #[test]
    fn webkit_sqlite_import_reads_utf16_preferences_from_a_read_only_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("localstorage.sqlite3");
        let platform = crate::profiles::platform();
        let mut expected = crate::profiles::Profiles::seeds();
        let mut custom = expected.default_profile().clone();
        custom.id = "webkit-custom".into();
        custom.name = "Imported WebKit profile".into();
        custom.program = "C:\\Tools\\shell.exe".into();
        expected.profiles.push(custom);
        expected.default_id = "webkit-custom".into();
        let profile_json = serde_json::to_string(&expected).unwrap();
        let utf16le = |text: &str| {
            text.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        {
            let db = rusqlite::Connection::open(&source).unwrap();
            db.execute(
                "CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value BLOB NOT NULL)",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO ItemTable(key, value) VALUES (?1, ?2)",
                rusqlite::params![
                    format!("xxterm.terminalProfiles.{platform}.v1"),
                    utf16le(&profile_json)
                ],
            )
            .unwrap();
            db.execute(
                "INSERT INTO ItemTable(key, value) VALUES (?1, ?2)",
                rusqlite::params![GROUP_KEY, utf16le("[7,9]")],
            )
            .unwrap();
            db.execute(
                "INSERT INTO ItemTable(key, value) VALUES (?1, ?2)",
                rusqlite::params![
                    "xxterm.terminalProfiles.other-platform.v1",
                    utf16le("not valid for this platform")
                ],
            )
            .unwrap();
            db.execute(
                "INSERT INTO ItemTable(key, value) VALUES (?1, ?2)",
                rusqlite::params!["unrelated-setting", utf16le("leave me alone")],
            )
            .unwrap();
        }
        let before = fs::read(&source).unwrap();

        let entries = scan(&source, platform).unwrap();
        assert_eq!(entries.len(), 1);
        let preview = entries.into_iter().next().unwrap().preview().unwrap();
        assert_eq!(preview.profiles.unwrap(), expected);
        assert_eq!(
            preview.collapsed_groups.unwrap(),
            std::collections::BTreeSet::from([7, 9])
        );
        assert_eq!(fs::read(&source).unwrap(), before);
    }

    #[test]
    #[ignore = "reads the local user's original WebView2 storage"]
    fn probe_reference_storage_without_printing_values() {
        let path = reference_storage_path().unwrap();
        let entries = scan(&path, crate::profiles::platform()).unwrap();
        for entry in &entries {
            println!(
                "origin: {}, profiles: {}, groups: {}, recovered: {}",
                entry.origin,
                entry.profiles.is_some(),
                entry.collapsed_groups.is_some(),
                entry.recovery.is_some()
            );
        }
        println!("Matching origins: {}", entries.len());
        for entry in entries {
            let preview = entry
                .preview()
                .expect("Recovered preference format is valid");
            println!(
                "Validated profiles: {}, groups: {}",
                preview.profiles.as_ref().map_or(0, |p| p.profiles.len()),
                preview.collapsed_groups.as_ref().map_or(0, |g| g.len())
            );
        }
    }
}
