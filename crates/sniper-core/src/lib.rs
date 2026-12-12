//! # Sniper Core
//!
//! Core types, configuration, and error handling for the Solana sniper bot.
//! This crate provides the foundational building blocks used across all other crates.

pub mod amm;
pub mod config;
pub mod curve;
pub mod error;
pub mod serde_pubkey;
pub mod txv1;
pub mod types;

pub use config::Config;
pub use curve::BondingCurveState;
pub use error::{Error, Result};
pub use types::*;
