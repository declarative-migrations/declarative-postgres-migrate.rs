//! Isolated CLI surface for evidence. Secrets are accepted via environment only.
#![forbid(unsafe_code)]
use anyhow::{bail, ensure, Result};
use dpm::state::{self, rollout, After, Before, Contract, Desired};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{self, BufRead},
    path::Path,
};

fn load(p: &str) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(p)?)?)
}
fn emit(v: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string(v)?);
    Ok(())
}
fn db() -> Result<String> {
    Ok(env::var("DPM_STATE_DB")?)
}

async fn run() -> Result<()> {
    let a: Vec<_> = env::args().skip(1).collect();
    let args: Vec<_> = a.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["materialize", out, files @ ..] => {
            state::materialize(
                Path::new(out),
                &files.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
            .await?
        }
        ["schema", ns] => emit(&state::schema(&db()?, ns).await?)?,
        ["d1-schema"] => emit(
            &state::d1_schema(
                &env::var("CLOUDFLARE_ACCOUNT_ID")?,
                &env::var("D1_DATABASE_ID")?,
                &env::var("D1_READ_TOKEN")?,
            )
            .await?,
        )?,
        ["capture", p, side, watermark, out] => {
            ensure!(matches!(*side, "before" | "after"), "invalid direction");
            state::capture(
                &Contract::parse(&fs::read(p)?)?,
                &db()?,
                watermark,
                Path::new(out),
                *side == "before",
            )
            .await?;
        }
        [cmd @ ("compare" | "verify" | "mcp"), p, left, right, desired, tail @ ..] => {
            let c = Contract::parse(&fs::read(p)?)?;
            let receipt = state::compare(
                &c,
                Before(Path::new(left)),
                After(Path::new(right)),
                Desired(&load(desired)?),
            )
            .await?;
            match (*cmd, tail) {
                ("compare", []) => emit(&receipt)?,
                ("verify", [expected]) => {
                    state::verify_rows(Before(Path::new(left)), After(Path::new(right))).await?;
                    ensure!(
                        load(expected)? == serde_json::to_value(&receipt)?,
                        "receipt mismatch"
                    )
                }
                ("mcp", []) => return mcp(serde_json::to_value(&receipt)?),
                _ => bail!("bad evidence arguments"),
            }
            ensure!(receipt.passed, "drift");
        }
        ["plan", p] => {
            let step: rollout::Step = serde_json::from_slice(&fs::read(p)?)?;
            println!("{}", state::digest(&step)?);
        }
        ["apply-local", p, path, approval] => {
            let step: rollout::Step = serde_json::from_slice(&fs::read(p)?)?;
            emit(&json!({"affected":rollout::apply(Path::new(path),&step,approval).await?}))?;
        }
        _ => bail!("see docs/state.md"),
    }
    Ok(())
}

// Bind a freshly recomputed comparison at startup. No path, SQL, network
// address, approval, or credentials can be supplied by a tool caller.
fn mcp(receipt: Value) -> Result<()> {
    let mut ready = false;
    for line in io::stdin().lock().lines() {
        let input = line?;
        ensure!(input.len() <= 65536, "request too long");
        let Ok(m) = serde_json::from_str::<Value>(&input) else {
            emit(
                &json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}),
            )?;
            continue;
        };
        if m.get("id").is_none() {
            continue;
        }
        let id = &m["id"];
        let result = match m["method"].as_str() {
            Some("initialize") => {
                ready = true;
                json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"dpm-state","version":env!("CARGO_PKG_VERSION")}})
            }
            Some("ping") => json!({}),
            Some("tools/list") if ready => {
                json!({"tools":(["migration_status","data_changes"].map(|name|json!({"name":name,"description":"Read recomputed migration evidence","inputSchema":{"type":"object","properties":{},"additionalProperties":false},"annotations":{"readOnlyHint":true}})))})
            }
            Some("tools/call")
                if ready && m["params"].get("arguments").is_none_or(|v| v == &json!({})) =>
            {
                let v=match m["params"]["name"].as_str(){
 Some("migration_status")=>json!({"passed":receipt["passed"],"schema_drift":receipt["schema_drift"],"access_drift":receipt["access_drift"]}),
 Some("data_changes")=>Value::Object(receipt["tables"].as_object().unwrap().iter().map(|(n,t)|(n.clone(),json!({"before":t[0]["rows"],"after":t[1]["rows"],"changes":t[2]}))).collect()),
 _=>{emit(&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"Unknown tool"}}))?;continue;}
 };
                json!({"content":[{"type":"text","text":v.to_string()}]})
            }
            _ => {
                emit(
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method unavailable"}}),
                )?;
                continue;
            }
        };
        emit(&json!({"jsonrpc":"2.0","id":id,"result":result}))?;
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        // Driver and parser errors can include credentials, row values and SQL.
        if e.downcast_ref::<sqlx::Error>().is_some()
            || e.downcast_ref::<serde_json::Error>().is_some()
            || e.downcast_ref::<reqwest::Error>().is_some()
        {
            eprintln!("dpm-state: database, provider or document error (details redacted)");
        } else {
            eprintln!("dpm-state: {e}");
        }
        std::process::exit(1);
    }
}
