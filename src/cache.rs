use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const PROMPT_VERSION: u32 = 3;
pub const MAX_CACHE_ROWS: usize = 20_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedTranslation {
    pub source_text: String,
    pub source_lang: String,
    pub english_text: String,
    pub nuance_note: Option<String>,
    pub model: String,
}

#[derive(Debug, Clone)]
pub struct CacheLookupItem<'a> {
    pub id: usize,
    pub source_lang: &'a str,
    pub text: &'a str,
}

pub struct TranslationCache {
    conn: Connection,
}

impl TranslationCache {
    pub fn default_path() -> Result<PathBuf> {
        let base = dirs::data_local_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join(".local/share")))
            .ok_or_else(|| anyhow!("could not determine local data directory"))?;
        Ok(base.join("omalate").join("cache.sqlite3"))
    }

    pub fn open_default() -> Result<Self> {
        let path = Self::default_path()?;
        Self::open(&path)
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create cache dir {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open SQLite cache {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=5000;
             CREATE TABLE IF NOT EXISTS translations (
                 cache_key TEXT PRIMARY KEY,
                 source_text TEXT NOT NULL,
                 source_lang TEXT NOT NULL,
                 english_text TEXT NOT NULL,
                 nuance_note TEXT,
                 model TEXT NOT NULL,
                 prompt_version INTEGER NOT NULL,
                 created_at INTEGER NOT NULL,
                 last_used_at INTEGER NOT NULL,
                 hit_count INTEGER NOT NULL DEFAULT 1
             );
             CREATE INDEX IF NOT EXISTS idx_translations_last_used
                 ON translations(last_used_at);",
        )
        .context("failed to initialize SQLite cache schema")?;
        Ok(Self { conn })
    }

    pub fn cache_key(model: &str, source_lang: &str, text: &str) -> String {
        let normalized = normalize_text(text);
        let mut hasher = Sha256::new();
        hasher.update(format!("v{PROMPT_VERSION}|{model}|{source_lang}|{normalized}").as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }

    pub fn lookup_batch(
        &self,
        model: &str,
        items: &[CacheLookupItem<'_>],
    ) -> Result<(HashMap<usize, CachedTranslation>, Vec<usize>)> {
        let now = now_unix();
        let mut hits = HashMap::new();
        let mut misses = Vec::new();

        let mut select_stmt = self.conn.prepare_cached(
            "SELECT source_text, source_lang, english_text, nuance_note, model
             FROM translations
             WHERE cache_key = ?1",
        )?;
        let mut touch_stmt = self.conn.prepare_cached(
            "UPDATE translations
             SET last_used_at = ?2, hit_count = hit_count + 1
             WHERE cache_key = ?1",
        )?;

        for item in items {
            let key = Self::cache_key(model, item.source_lang, item.text);
            let row = select_stmt
                .query_row(params![key], |r| {
                    Ok(CachedTranslation {
                        source_text: r.get(0)?,
                        source_lang: r.get(1)?,
                        english_text: r.get(2)?,
                        nuance_note: r.get(3)?,
                        model: r.get(4)?,
                    })
                })
                .optional()?;
            if let Some(cached) = row {
                let _ = touch_stmt.execute(params![key, now]);
                hits.insert(item.id, cached);
            } else {
                misses.push(item.id);
            }
        }

        Ok((hits, misses))
    }

    pub fn upsert_batch(&mut self, model: &str, entries: &[CachedTranslation]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let now = now_unix();
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO translations (
                     cache_key, source_text, source_lang, english_text, nuance_note,
                     model, prompt_version, created_at, last_used_at, hit_count
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, 1)
                 ON CONFLICT(cache_key) DO UPDATE SET
                     english_text = excluded.english_text,
                     nuance_note = excluded.nuance_note,
                     last_used_at = excluded.last_used_at,
                     hit_count = translations.hit_count + 1",
            )?;
            for entry in entries {
                let key = Self::cache_key(model, &entry.source_lang, &entry.source_text);
                stmt.execute(params![
                    key,
                    entry.source_text,
                    entry.source_lang,
                    entry.english_text,
                    entry.nuance_note,
                    model,
                    PROMPT_VERSION,
                    now,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn prune(&self, max_rows: usize) -> Result<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM translations", [], |r| r.get(0))?;
        if count <= max_rows as i64 {
            return Ok(0);
        }
        let excess = count - max_rows as i64;
        let deleted = self.conn.execute(
            "DELETE FROM translations
             WHERE cache_key IN (
                 SELECT cache_key FROM translations
                 ORDER BY last_used_at ASC
                 LIMIT ?1
             )",
            params![excess],
        )?;
        Ok(deleted)
    }

    #[cfg(test)]
    pub fn row_count(&self) -> Result<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM translations", [], |r| r.get(0))?;
        Ok(count as usize)
    }
}

pub fn normalize_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "omalate_test_{name}_{}_{}.sqlite3",
            std::process::id(),
            now_unix()
        ))
    }

    #[test]
    fn upsert_and_lookup_batch_hits() {
        let path = temp_db("upsert_hit");
        let mut cache = TranslationCache::open(&path).unwrap();
        let entries = vec![CachedTranslation {
            source_text: "猫の手も借りたい".into(),
            source_lang: "ja".into(),
            english_text: "I'm completely swamped".into(),
            nuance_note: Some("Literally 'I'd even borrow a cat's paw'.".into()),
            model: "gpt-6-luna".into(),
        }];
        cache.upsert_batch("gpt-6-luna", &entries).unwrap();

        let (hits, misses) = cache
            .lookup_batch(
                "gpt-6-luna",
                &[
                    CacheLookupItem {
                        id: 1,
                        source_lang: "ja",
                        text: "  猫の手も借りたい  ",
                    },
                    CacheLookupItem {
                        id: 2,
                        source_lang: "es",
                        text: "Hola mundo",
                    },
                ],
            )
            .unwrap();

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[&1].english_text, "I'm completely swamped");
        assert_eq!(misses, vec![2]);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn prune_keeps_newest_entries() {
        let path = temp_db("prune");
        let mut cache = TranslationCache::open(&path).unwrap();
        let entries: Vec<CachedTranslation> = (0..5)
            .map(|i| CachedTranslation {
                source_text: format!("phrase {i}"),
                source_lang: "es".into(),
                english_text: format!("translated {i}"),
                nuance_note: None,
                model: "gpt-6-luna".into(),
            })
            .collect();
        cache.upsert_batch("gpt-6-luna", &entries).unwrap();
        assert_eq!(cache.row_count().unwrap(), 5);
        let deleted = cache.prune(3).unwrap();
        assert_eq!(deleted, 2);
        assert_eq!(cache.row_count().unwrap(), 3);
        let _ = fs::remove_file(path);
    }
}
