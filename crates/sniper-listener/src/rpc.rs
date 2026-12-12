//! RPC WebSocket listener implementation.
//!
//! `logsSubscribe` delivers the log lines of every transaction that mentions a
//! program. For pump.fun that is a few hundred per second, almost all trades,
//! and each forwarded transaction costs the decoder a `getTransaction` round
//! trip. So the listener filters on the logs it already has: by default only
//! successful transactions whose logs contain a pool-creation instruction
//! (`Instruction: Create` / `Instruction: CreateV2`) are forwarded.

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Signature;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, error, info, warn};

use sniper_core::{config::RpcConfig, programs, ParsedTransaction, Result};

use crate::traits::{Listener, TransactionEvent};

/// Log lines pump.fun emits for coin creation (Anchor `msg!` of the instruction name).
pub const PUMP_CREATE_LOGS: [&str; 2] = [
    "Program log: Instruction: Create",
    "Program log: Instruction: CreateV2",
];

/// RPC WebSocket listener for transaction streaming.
pub struct RpcListener {
    config: RpcConfig,
    running: Arc<AtomicBool>,
    /// Programs to subscribe to (one `logsSubscribe` each).
    program_filters: Vec<Pubkey>,
    /// Forward a transaction only if one of its log lines equals one of
    /// these. Empty forwards everything.
    log_filters: Vec<String>,
    /// Notifications dropped because the consumer couldn't keep up.
    dropped: Arc<AtomicU64>,
}

impl RpcListener {
    /// Create a listener for pump.fun coin creations.
    pub fn new(config: RpcConfig) -> Self {
        Self {
            config,
            running: Arc::new(AtomicBool::new(false)),
            program_filters: vec![*programs::PUMP_FUN_PROGRAM],
            log_filters: PUMP_CREATE_LOGS.iter().map(|s| s.to_string()).collect(),
            dropped: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Add a program to subscribe to.
    pub fn with_program_filter(mut self, program: Pubkey) -> Self {
        self.program_filters.push(program);
        self
    }

    /// Replace the log-line filter (empty = forward every transaction).
    pub fn with_log_filters(mut self, filters: Vec<String>) -> Self {
        self.log_filters = filters;
        self
    }

    /// Notifications dropped so far because the consumer was behind.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Get the WebSocket URL from config.
    fn ws_url(&self) -> String {
        if let Some(ref ws) = self.config.ws_endpoint {
            ws.clone()
        } else {
            self.config
                .endpoint
                .replace("https://", "wss://")
                .replace("http://", "ws://")
        }
    }
}

/// Turn one WebSocket text frame into a transaction worth decoding.
///
/// Returns `None` for subscription replies, failed transactions, and
/// transactions whose logs don't match `log_filters`.
pub fn parse_notification(text: &str, log_filters: &[String]) -> Option<ParsedTransaction> {
    let n: LogsNotificationWrapper = serde_json::from_str(text).ok()?;
    if n.method != "logsNotification" {
        return None;
    }
    let v = n.params?.result;
    if v.value.err.as_ref().is_some_and(|e| !e.is_null()) {
        return None;
    }
    if !log_filters.is_empty()
        && !v
            .value
            .logs
            .iter()
            .any(|l| log_filters.iter().any(|f| l == f))
    {
        return None;
    }
    let signature = Signature::from_str(&v.value.signature).ok()?;
    let program_ids = v
        .value
        .logs
        .iter()
        .filter_map(|log| {
            let rest = log.strip_prefix("Program ")?;
            let (id, tail) = rest.split_once(' ')?;
            tail.starts_with("invoke").then(|| Pubkey::from_str(id).ok()).flatten()
        })
        .collect();
    Some(ParsedTransaction {
        signature,
        slot: v.context.slot,
        block_time: None,
        data: vec![],
        account_keys: vec![],
        program_ids,
        success: true,
    })
}

#[async_trait]
impl Listener for RpcListener {
    async fn start(&self) -> Result<mpsc::Receiver<TransactionEvent>> {
        let (tx, rx) = mpsc::channel(1000);
        let ws_url = self.ws_url();
        let running = self.running.clone();
        let program_filters = self.program_filters.clone();
        let log_filters = self.log_filters.clone();
        let commitment = self.config.commitment.clone();
        let dropped = self.dropped.clone();

        running.store(true, Ordering::SeqCst);

        tokio::spawn(async move {
            // Launches are missed while disconnected, so reconnect fast and
            // back off only if the server keeps refusing.
            let mut delay = std::time::Duration::from_millis(250);
            while running.load(Ordering::SeqCst) {
                info!(url = %ws_url, "Connecting to RPC WebSocket");

                match connect_async(&ws_url).await {
                    Ok((mut ws_stream, _)) => {
                        info!("WebSocket connected");
                        delay = std::time::Duration::from_millis(250);
                        let _ = tx.send(TransactionEvent::Connected).await;

                        for (i, program) in program_filters.iter().enumerate() {
                            let subscribe_msg = serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": i + 1,
                                "method": "logsSubscribe",
                                "params": [
                                    {"mentions": [program.to_string()]},
                                    {"commitment": commitment}
                                ]
                            });
                            if let Err(e) = ws_stream
                                .send(Message::Text(subscribe_msg.to_string().into()))
                                .await
                            {
                                error!(error = %e, "Failed to subscribe");
                                break;
                            }
                            debug!(program = %program, "Subscribed to program logs");
                        }

                        while let Some(msg_result) = ws_stream.next().await {
                            if !running.load(Ordering::SeqCst) {
                                break;
                            }
                            match msg_result {
                                Ok(Message::Text(text)) => {
                                    let Some(parsed) = parse_notification(&text, &log_filters)
                                    else {
                                        continue;
                                    };
                                    // Never block the socket on a slow consumer:
                                    // the server disconnects readers that fall behind.
                                    match tx.try_send(TransactionEvent::Transaction(parsed)) {
                                        Ok(()) => {}
                                        Err(mpsc::error::TrySendError::Full(_)) => {
                                            let n = dropped.fetch_add(1, Ordering::Relaxed) + 1;
                                            if n.is_power_of_two() {
                                                warn!(dropped = n, "Consumer behind, dropping notifications");
                                            }
                                        }
                                        Err(mpsc::error::TrySendError::Closed(_)) => {
                                            warn!("Channel closed, stopping listener");
                                            running.store(false, Ordering::SeqCst);
                                            break;
                                        }
                                    }
                                }
                                Ok(Message::Ping(data)) => {
                                    let _ = ws_stream.send(Message::Pong(data)).await;
                                }
                                Ok(Message::Close(_)) => {
                                    warn!("WebSocket closed by server");
                                    break;
                                }
                                Err(e) => {
                                    error!(error = %e, "WebSocket error");
                                    break;
                                }
                                _ => {}
                            }
                        }

                        let _ = tx
                            .send(TransactionEvent::Disconnected("Connection lost".to_string()))
                            .await;
                    }
                    Err(e) => {
                        error!(error = %e, "Failed to connect to WebSocket");
                        let _ = tx
                            .send(TransactionEvent::Disconnected(format!(
                                "Connection failed: {}",
                                e
                            )))
                            .await;
                    }
                }

                if running.load(Ordering::SeqCst) {
                    warn!(delay_ms = delay.as_millis() as u64, "Reconnecting");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(std::time::Duration::from_secs(10));
                }
            }

            let _ = tx.send(TransactionEvent::Stopped).await;
            info!("RPC listener stopped");
        });

        Ok(rx)
    }

    async fn stop(&self) -> Result<()> {
        self.running.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    fn name(&self) -> &'static str {
        "RPC WebSocket"
    }
}

// JSON-RPC types for WebSocket messages

#[derive(Debug, Deserialize)]
struct LogsNotificationWrapper {
    method: String,
    params: Option<LogsNotificationParams>,
}

#[derive(Debug, Deserialize)]
struct LogsNotificationParams {
    result: LogsResult,
}

#[derive(Debug, Deserialize)]
struct LogsResult {
    context: Context,
    value: LogsValue,
}

#[derive(Debug, Deserialize)]
struct Context {
    slot: u64,
}

#[derive(Debug, Deserialize)]
struct LogsValue {
    signature: String,
    err: Option<serde_json::Value>,
    logs: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIG: &str =
        "4PenvsM4SVVC3NDKuc4LAHg1xnbinjRRZqrFzyEK7xknLpRWrLt8T5XACV5m3X5JVevBqMtqCbAoxUPVEmFZHH5X";

    fn note(err: serde_json::Value, logs: &[&str]) -> String {
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "logsNotification",
            "params": {
                "subscription": 35,
                "result": {
                    "context": {"slot": 479_444_663},
                    "value": {"signature": SIG, "err": err, "logs": logs}
                }
            }
        })
        .to_string()
    }

    fn filters() -> Vec<String> {
        PUMP_CREATE_LOGS.iter().map(|s| s.to_string()).collect()
    }

    /// Log shape of a real create_v2 launch.
    const CREATE_V2_LOGS: [&str; 6] = [
        "Program ComputeBudget111111111111111111111111111111 invoke [1]",
        "Program ComputeBudget111111111111111111111111111111 success",
        "Program 6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P invoke [1]",
        "Program log: Instruction: CreateV2",
        "Program TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb invoke [2]",
        "Program 6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P success",
    ];

    #[test]
    fn forwards_successful_creates() {
        let t = parse_notification(&note(serde_json::Value::Null, &CREATE_V2_LOGS), &filters()).unwrap();
        assert_eq!(t.signature.to_string(), SIG);
        assert_eq!(t.slot, 479_444_663);
        assert!(t.success);
        assert!(t.program_ids.contains(&programs::PUMP_FUN_PROGRAM));
        assert_eq!(t.program_ids.len(), 3);
        // Legacy create too.
        let legacy = ["Program log: Instruction: Create"];
        assert!(parse_notification(&note(serde_json::Value::Null, &legacy), &filters()).is_some());
    }

    #[test]
    fn drops_trades_failures_and_lookalikes() {
        let f = filters();
        let sell = ["Program 6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P invoke [1]", "Program log: Instruction: SellV3"];
        assert!(parse_notification(&note(serde_json::Value::Null, &sell), &f).is_none());
        let failed = serde_json::json!({"InstructionError": [2, {"Custom": 6023}]});
        assert!(parse_notification(&note(failed, &CREATE_V2_LOGS), &f).is_none());
        // Substring lookalikes (other programs) don't match.
        let look = ["Program log: Instruction: CreateIdempotent", "Program log: CreatePool"];
        assert!(parse_notification(&note(serde_json::Value::Null, &look), &f).is_none());
        // Subscription replies and junk are ignored.
        assert!(parse_notification(r#"{"jsonrpc":"2.0","result":35,"id":1}"#, &f).is_none());
        assert!(parse_notification("not json", &f).is_none());
    }

    #[test]
    fn empty_filter_forwards_everything_successful() {
        let sell = ["Program log: Instruction: SellV3"];
        assert!(parse_notification(&note(serde_json::Value::Null, &sell), &[]).is_some());
    }
}
