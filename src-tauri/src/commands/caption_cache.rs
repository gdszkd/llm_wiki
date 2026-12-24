use std::collections::HashMap;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::DateTime;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

const CAPTION_CACHE_DB_REL: &str = ".llm-wiki/caption-cache.db";
const LEGACY_CAPTION_CACHE_REL: &str = ".llm-wiki/image-caption-cache.json";
const SQL_IN_CHUNK_SIZE: usize = 400;

static PROJECT_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptionCachePutEntry {
    pub cache_key: String,
    pub image_hash: String,
    #[serde(default)]
    pub output_language: Option<String>,
    pub caption: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub captured_at: String,
}

fn normalize_path_key(project_path: &str) -> String {
    project_path
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string()
}

fn project_lock(project_path: &str) -> Arc<Mutex<()>> {
    let key = normalize_path_key(project_path);
    let map = PROJECT_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn with_project_lock<T>(
    project_path: &str,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let lock = project_lock(project_path);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

fn caption_db_path(project_path: &str) -> PathBuf {
    Path::new(project_path).join(CAPTION_CACHE_DB_REL)
}

fn legacy_caption_json_path(project_path: &str) -> PathBuf {
    Path::new(project_path).join(LEGACY_CAPTION_CACHE_REL)
}

fn normalize_caption_language(output_language: Option<&str>) -> String {
    let Some(raw) = output_language else {
        return String::new();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return String::new();
    }
    trimmed.to_lowercase()
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn extract_image_hash(cache_key: &str, entry_hash: Option<&str>) -> Option<String> {
    if let Some(h) = entry_hash.map(str::trim).filter(|h| !h.is_empty()) {
        return Some(h.to_string());
    }
    if is_sha256_hex(cache_key) {
        return Some(cache_key.to_string());
    }
    if let Some((prefix, _)) = cache_key.split_once("::language:") {
        if is_sha256_hex(prefix) {
            return Some(prefix.to_string());
        }
    }
    None
}

fn parse_captured_at_ms(captured_at: &str) -> i64 {
    let trimmed = captured_at.trim();
    if trimmed.is_empty() {
        return 0;
    }
    DateTime::parse_from_rfc3339(trimmed)
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0)
}

fn open_caption_cache_db(project_path: &str) -> Result<Connection, String> {
    let db_path = caption_db_path(project_path);
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "Failed to create caption cache directory '{}': {e}",
                parent.display()
            )
        })?;
    }

    let conn = Connection::open(&db_path).map_err(|e| {
        format!(
            "Failed to open caption cache database '{}': {e}",
            db_path.display()
        )
    })?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         CREATE TABLE IF NOT EXISTS caption_entries (
             cache_key TEXT PRIMARY KEY,
             image_hash TEXT NOT NULL,
             output_language TEXT NOT NULL DEFAULT '',
             caption TEXT NOT NULL,
             mime_type TEXT NOT NULL DEFAULT '',
             model TEXT NOT NULL DEFAULT '',
             captured_at TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX IF NOT EXISTS idx_caption_entries_hash
             ON caption_entries(image_hash);
         CREATE TABLE IF NOT EXISTS caption_cache_meta (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );",
    )
    .map_err(|e| format!("Failed to initialize caption cache schema: {e}"))?;

    maybe_import_legacy_json(&conn, project_path)?;
    Ok(conn)
}

fn maybe_import_legacy_json(conn: &Connection, project_path: &str) -> Result<(), String> {
    let already_imported: Option<String> = conn
        .query_row(
            "SELECT value FROM caption_cache_meta WHERE key = 'legacy_json_imported'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("Failed to read caption_cache_meta: {e}"))?;
    if already_imported.is_some() {
        return Ok(());
    }

    let existing_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM caption_entries", [], |row| row.get(0))
        .map_err(|e| format!("Failed to count caption_entries: {e}"))?;
    if existing_count > 0 {
        let _ = conn.execute(
            "INSERT OR REPLACE INTO caption_cache_meta (key, value) VALUES ('legacy_json_imported', 'existing')",
            [],
        );
        return Ok(());
    }

    let legacy_path = legacy_caption_json_path(project_path);
    if !legacy_path.is_file() {
        let _ = conn.execute(
            "INSERT OR REPLACE INTO caption_cache_meta (key, value) VALUES ('legacy_json_imported', 'absent')",
            [],
        );
        return Ok(());
    }

    let file = match File::open(&legacy_path) {
        Ok(f) => f,
        Err(_) => return Ok(()),
    };
    let parsed: serde_json::Value = match serde_json::from_reader(BufReader::new(file)) {
        Ok(v) => v,
        Err(_) => {
            let _ = conn.execute(
                "INSERT OR REPLACE INTO caption_cache_meta (key, value) VALUES ('legacy_json_imported', 'invalid')",
                [],
            );
            return Ok(());
        }
    };

    let Some(obj) = parsed.as_object() else {
        let _ = conn.execute(
            "INSERT OR REPLACE INTO caption_cache_meta (key, value) VALUES ('legacy_json_imported', 'invalid')",
            [],
        );
        return Ok(());
    };

    let mut imported_count: usize = 0;
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("Failed to start legacy caption cache import tx: {e}"))?;
    {
        let mut stmt = tx
            .prepare(
                "INSERT OR IGNORE INTO caption_entries (
                    cache_key, image_hash, output_language, caption, mime_type, model, captured_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .map_err(|e| format!("Failed to prepare legacy caption cache import: {e}"))?;

        for (cache_key, value) in obj {
            let Some(entry) = value.as_object() else {
                continue;
            };
            let Some(caption) = entry.get("caption").and_then(|v| v.as_str()) else {
                continue;
            };
            let entry_hash = entry.get("imageHash").and_then(|v| v.as_str());
            let Some(image_hash) = extract_image_hash(cache_key, entry_hash) else {
                continue;
            };
            let output_language = normalize_caption_language(
                entry.get("outputLanguage").and_then(|v| v.as_str()),
            );
            let mime_type = entry
                .get("mimeType")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let model = entry.get("model").and_then(|v| v.as_str()).unwrap_or("");
            let captured_at = entry
                .get("capturedAt")
                .and_then(|v| v.as_str())
                .unwrap_or("");

            stmt.execute(params![
                cache_key,
                image_hash,
                output_language,
                caption,
                mime_type,
                model,
                captured_at,
            ])
            .map_err(|e| format!("Failed to import legacy caption entry '{cache_key}': {e}"))?;
            imported_count += 1;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO caption_cache_meta (key, value) VALUES ('legacy_json_imported', ?1)",
        params![imported_count.to_string()],
    )
    .map_err(|e| format!("Failed to record legacy caption cache import marker: {e}"))?;
    tx.commit()
        .map_err(|e| format!("Failed to commit legacy caption cache import: {e}"))?;

    Ok(())
}

fn get_by_keys_sync(
    project_path: &str,
    keys: &[String],
) -> Result<HashMap<String, String>, String> {
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    with_project_lock(project_path, || {
        let conn = open_caption_cache_db(project_path)?;
        let mut out = HashMap::new();
        for chunk in keys.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT cache_key, caption FROM caption_entries WHERE cache_key IN ({placeholders})"
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| format!("Failed to prepare caption_cache_get_by_keys: {e}"))?;
            let params_iter = rusqlite::params_from_iter(chunk.iter());
            let rows = stmt
                .query_map(params_iter, |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| format!("Failed to query caption_cache_get_by_keys: {e}"))?;
            for row in rows {
                let (k, v) = row.map_err(|e| format!("Failed to read caption row: {e}"))?;
                out.insert(k, v);
            }
        }
        Ok(out)
    })
}

fn get_by_hashes_sync(
    project_path: &str,
    hashes: &[String],
    output_language: Option<&str>,
) -> Result<HashMap<String, String>, String> {
    if hashes.is_empty() {
        return Ok(HashMap::new());
    }
    let target_lang = normalize_caption_language(output_language);
    with_project_lock(project_path, || {
        let conn = open_caption_cache_db(project_path)?;
        let mut out: HashMap<String, String> = HashMap::new();
        let mut selected_ts: HashMap<String, i64> = HashMap::new();

        for chunk in hashes.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT image_hash, output_language, caption, captured_at
                 FROM caption_entries
                 WHERE image_hash IN ({placeholders})"
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| format!("Failed to prepare caption_cache_get_by_hashes: {e}"))?;
            let params_iter = rusqlite::params_from_iter(chunk.iter());
            let rows = stmt
                .query_map(params_iter, |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })
                .map_err(|e| format!("Failed to query caption_cache_get_by_hashes: {e}"))?;
            for row in rows {
                let (image_hash, entry_lang, caption, captured_at) =
                    row.map_err(|e| format!("Failed to read caption row: {e}"))?;
                let normalized_entry_lang = normalize_caption_language(Some(&entry_lang));
                if !target_lang.is_empty() && normalized_entry_lang != target_lang {
                    continue;
                }
                let ts = parse_captured_at_ms(&captured_at);
                if target_lang.is_empty() {
                    if selected_ts.get(&image_hash).copied().unwrap_or(-1) > ts {
                        continue;
                    }
                    selected_ts.insert(image_hash.clone(), ts);
                } else if selected_ts.get(&image_hash).copied().unwrap_or(-1) > ts {
                    continue;
                } else {
                    selected_ts.insert(image_hash.clone(), ts);
                }
                out.insert(image_hash, caption);
            }
        }
        Ok(out)
    })
}

fn put_many_sync(project_path: &str, entries: &[CaptionCachePutEntry]) -> Result<usize, String> {
    if entries.is_empty() {
        return Ok(0);
    }
    with_project_lock(project_path, || {
        let conn = open_caption_cache_db(project_path)?;
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("Failed to start caption_cache_put_many tx: {e}"))?;
        let mut written = 0usize;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR REPLACE INTO caption_entries (
                        cache_key, image_hash, output_language, caption, mime_type, model, captured_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .map_err(|e| format!("Failed to prepare caption_cache_put_many: {e}"))?;
            for entry in entries {
                let normalized_lang =
                    normalize_caption_language(entry.output_language.as_deref());
                stmt.execute(params![
                    entry.cache_key,
                    entry.image_hash,
                    normalized_lang,
                    entry.caption,
                    entry.mime_type,
                    entry.model,
                    entry.captured_at,
                ])
                .map_err(|e| {
                    format!(
                        "Failed to upsert caption entry '{}': {e}",
                        entry.cache_key
                    )
                })?;
                written += 1;
            }
        }
        tx.commit()
            .map_err(|e| format!("Failed to commit caption_cache_put_many: {e}"))?;
        Ok(written)
    })
}

#[tauri::command]
pub async fn caption_cache_get_by_keys(
    project_path: String,
    keys: Vec<String>,
) -> Result<HashMap<String, String>, String> {
    tokio::task::spawn_blocking(move || get_by_keys_sync(&project_path, &keys))
        .await
        .map_err(|e| format!("caption_cache_get_by_keys task failed: {e}"))?
}

#[tauri::command]
pub async fn caption_cache_get_by_hashes(
    project_path: String,
    hashes: Vec<String>,
    output_language: Option<String>,
) -> Result<HashMap<String, String>, String> {
    tokio::task::spawn_blocking(move || {
        get_by_hashes_sync(&project_path, &hashes, output_language.as_deref())
    })
    .await
    .map_err(|e| format!("caption_cache_get_by_hashes task failed: {e}"))?
}

#[tauri::command]
pub async fn caption_cache_put_many(
    project_path: String,
    entries: Vec<CaptionCachePutEntry>,
) -> Result<usize, String> {
    tokio::task::spawn_blocking(move || put_many_sync(&project_path, &entries))
        .await
        .map_err(|e| format!("caption_cache_put_many task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_project_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "llm-wiki-caption-cache-{label}-{}",
            Uuid::new_v4()
        ));
        fs::create_dir_all(dir.join(".llm-wiki")).unwrap();
        dir
    }

    #[test]
    fn imports_legacy_json_once_and_queries_by_key_and_hash() {
        let dir = temp_project_dir("legacy");
        let pp = dir.to_string_lossy().to_string();
        let h1 = "a".repeat(64);
        let h2 = "b".repeat(64);
        let legacy = serde_json::json!({
            format!("{h1}"): {
                "caption": "old neutral caption",
                "mimeType": "image/png",
                "model": "vl-1",
                "capturedAt": "2026-01-01T00:00:00Z"
            },
            format!("{h1}::language:chinese"): {
                "caption": "最新中文描述",
                "mimeType": "image/png",
                "model": "vl-2",
                "capturedAt": "2026-12-24T00:00:00Z",
                "imageHash": h1,
                "outputLanguage": "Chinese"
            },
            format!("{h2}::language:english"): {
                "caption": "english chart",
                "mimeType": "image/jpeg",
                "model": "vl-2",
                "capturedAt": "2026-12-20T00:00:00Z",
                "imageHash": h2,
                "outputLanguage": "English"
            }
        });
        fs::write(
            legacy_caption_json_path(&pp),
            serde_json::to_string_pretty(&legacy).unwrap(),
        )
        .unwrap();

        // Exact key lookup
        let by_key = get_by_keys_sync(&pp, &[format!("{h1}::language:chinese"), h1.clone()]).unwrap();
        assert_eq!(by_key.get(&format!("{h1}::language:chinese")).map(String::as_str), Some("最新中文描述"));
        assert_eq!(by_key.get(&h1).map(String::as_str), Some("old neutral caption"));

        // Language-filtered hash lookup
        let zh = get_by_hashes_sync(&pp, &[h1.clone(), h2.clone()], Some("Chinese")).unwrap();
        assert_eq!(zh.get(&h1).map(String::as_str), Some("最新中文描述"));
        assert!(!zh.contains_key(&h2));

        // Language-neutral hash lookup picks newest capturedAt
        let any = get_by_hashes_sync(&pp, &[h1.clone()], None).unwrap();
        assert_eq!(any.get(&h1).map(String::as_str), Some("最新中文描述"));

        // Corrupting legacy JSON afterwards has no effect because import ran once
        fs::write(legacy_caption_json_path(&pp), "{corrupt").unwrap();
        let again = get_by_keys_sync(&pp, &[format!("{h2}::language:english")]).unwrap();
        assert_eq!(again.get(&format!("{h2}::language:english")).map(String::as_str), Some("english chart"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn put_many_upserts_and_chunks_over_400_keys() {
        let dir = temp_project_dir("chunk");
        let pp = dir.to_string_lossy().to_string();

        let mut entries = Vec::new();
        let mut keys = Vec::new();
        for i in 0..450usize {
            let hash = format!("{i:064x}");
            let key = format!("{hash}::language:chinese");
            keys.push(key.clone());
            entries.push(CaptionCachePutEntry {
                cache_key: key,
                image_hash: hash,
                output_language: Some("Chinese".to_string()),
                caption: format!("caption-{i}"),
                mime_type: "image/png".to_string(),
                model: "k3.2-flash".to_string(),
                captured_at: "2026-12-24T05:00:00Z".to_string(),
            });
        }

        let written = put_many_sync(&pp, &entries).unwrap();
        assert_eq!(written, 450);

        let fetched = get_by_keys_sync(&pp, &keys).unwrap();
        assert_eq!(fetched.len(), 450);
        assert_eq!(fetched.get(&keys[0]).map(String::as_str), Some("caption-0"));
        assert_eq!(fetched.get(&keys[449]).map(String::as_str), Some("caption-449"));

        let _ = fs::remove_dir_all(&dir);
    }
}
