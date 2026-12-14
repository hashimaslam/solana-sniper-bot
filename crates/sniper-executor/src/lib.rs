//! # Sniper Executor
//!
//! Transaction building, signing, and submission for sniping pools.
//! Supports priority fees, compute limits, and pluggable senders (RPC, Jito).

pub mod jito;
pub mod paper;
pub mod pump_amm;
pub mod pump_fun;
pub mod sender;
pub mod transaction;

pub use jito::{JitoClient, JitoSender};
pub use paper::{PaperExecutor, PaperJournal};
pub use pump_fun::PumpFunExecutor;
pub use sender::{RaceSender, RpcSender, TxSender};
pub use transaction::{Executor, ExitQuote, TransactionBuilder, Venue};
