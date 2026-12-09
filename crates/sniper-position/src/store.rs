//! On-disk persistence for positions.
//!
//! The file is rewritten atomically (temp file + rename) on every state
//! change, so a crash leaves either the old or the new snapshot, never a
//! partial one. Closed positions are dropped from the file; only positions
//! that still need managing (open, closing, failed) are kept.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use sniper_core::{Error, Pool, Result};

use crate::manager::PositionStatus;
use crate::rules::ExitReason;

/// Bump when the record layout changes incompatibly.
pub const STORE_VERSION: u32 = 1;

/// Serializable form of a position.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PositionRecord {
    pub pool: Pool,
    pub token_amount: u64,
    pub cost_lamports: u64,
    /// Unix timestamp (seconds) when the position opened.
    pub opened_at_unix: i64,
    pub peak_value_lamports: u64,
    pub last_value_lamports: u64,
    pub status: PositionStatus,
    pub sell_attempts: u32,
    pub exit_reason: Option<ExitReason>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoreFile {
    version: u32,
    positions: Vec<PositionRecord>,
}

/// JSON file holding position records.
#[derive(Debug, Clone)]
pub struct PositionStore {
    path: PathBuf,
}

impl PositionStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load records. A missing file is an empty store, not an error.
    pub fn load(&self) -> Result<Vec<PositionRecord>> {
        let raw = match std::fs::read_to_string(&self.path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        let file: StoreFile = serde_json::from_str(&raw).map_err(|e| {
            Error::Serialization(format!("corrupt position store {}: {}", self.path.display(), e))
        })?;
        if file.version != STORE_VERSION {
            return Err(Error::Serialization(format!(
                "position store {} has version {}, expected {}",
                self.path.display(),
                file.version,
                STORE_VERSION
            )));
        }
        Ok(file.positions)
    }

    /// Atomically replace the file with `records`.
    pub fn save(&self, records: &[PositionRecord]) -> Result<()> {
        let file = StoreFile {
            version: STORE_VERSION,
            positions: records.to_vec(),
        };
        let json = serde_json::to_vec_pretty(&file)?;
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use solana_sdk::pubkey::Pubkey;
    use sniper_core::{programs, PoolType};

    fn record() -> PositionRecord {
        let curve = Pubkey::new_unique();
        PositionRecord {
            pool: Pool {
                address: curve,
                token_mint: Pubkey::new_unique(),
                quote_mint: *programs::WSOL_MINT,
                pool_type: PoolType::PumpFun,
                initial_liquidity_lamports: 0,
                token_reserve: 0,
                creation_slot: 7,
                created_at: Utc::now(),
                creator: Some(Pubkey::new_unique()),
                bonding_curve: Some(curve),
                token_program: Some(*programs::TOKEN_2022_PROGRAM),
                is_mayhem_mode: false,
            },
            token_amount: 123,
            cost_lamports: 1_000,
            opened_at_unix: 1_790_000_000,
            peak_value_lamports: 1_500,
            last_value_lamports: 1_200,
            status: PositionStatus::Open,
            sell_attempts: 1,
            exit_reason: Some(ExitReason::TakeProfit { pnl_pct: 50.0 }),
        }
    }

    fn tmp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sniper-store-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("nested").join("positions.json")
    }

    #[test]
    fn missing_file_is_empty() {
        let s = PositionStore::new(tmp_path("missing"));
        assert!(s.load().unwrap().is_empty());
    }

    #[test]
    fn round_trips_and_creates_dirs() {
        let path = tmp_path("roundtrip");
        let s = PositionStore::new(&path);
        let recs = vec![record(), record()];
        s.save(&recs).unwrap();
        assert_eq!(s.load().unwrap(), recs);
        // No temp file left behind.
        assert!(!path.with_extension("json.tmp").exists());
        // Overwrite shrinks cleanly.
        s.save(&recs[..1]).unwrap();
        assert_eq!(s.load().unwrap().len(), 1);
    }

    #[test]
    fn rejects_corrupt_and_wrong_version() {
        let path = tmp_path("corrupt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{not json").unwrap();
        assert!(PositionStore::new(&path).load().is_err());
        std::fs::write(&path, br#"{"version":99,"positions":[]}"#).unwrap();
        let e = PositionStore::new(&path).load().unwrap_err().to_string();
        assert!(e.contains("version 99"), "{}", e);
    }
}
