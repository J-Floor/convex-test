#![forbid(unsafe_code)]

use std::io::{self, BufRead, Write};

use convex_test_core::ConvexRegistry;
use serde::Deserialize;

#[derive(Deserialize)]
struct BridgeRequest {
    op: String,
    payload: serde_json::Value,
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut registry = ConvexRegistry::new();

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<BridgeRequest>(&line) {
            Ok(req) => {
                let payload_str = match req.payload {
                    serde_json::Value::String(s) => s,
                    other => serde_json::to_string(&other).unwrap_or_else(|_| "{}".to_string()),
                };
                registry.dispatch(&req.op, &payload_str)
            }
            Err(e) => serde_json::json!({
                "ok": false,
                "error": { "name": "Error", "message": format!("Invalid bridge request: {e}") }
            })
            .to_string(),
        };
        writeln!(out, "{resp}")?;
        out.flush()?;
    }

    Ok(())
}
