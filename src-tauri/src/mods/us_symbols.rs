//! 4.0.14 (user): the US symbol list follows new listings by itself. `symbols:us-directory` downloads Nasdaq Trader's
//! public symbol directory (nasdaqlisted.txt + otherlisted.txt: every NASDAQ / NYSE / NYSE American / NYSE Arca / Cboe
//! listing) at most once a day, keeps it in `<user data>/symbol-directory/us.json`, and returns
//! `{ok, data: {at, rows: [{symbol, name, exchange}]}}`. The renderer adds the rows its bundled list does not have.
//! A failed download answers with the last saved copy (`stale: true`), or `{ok: false}` when there is none.
use super::market_common::{arg, now_ms, read_json, write_replace};
use crate::ipc::{Ctx, Router};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

const UA: &str = "Mozilla/5.0";
const DAY_MS: f64 = 20.0 * 3600.0 * 1000.0; // "once a day", with room for an app started at a different hour
const NASDAQ: &str = "https://www.nasdaqtrader.com/dynamic/SymDir/nasdaqlisted.txt";
const OTHER: &str = "https://www.nasdaqtrader.com/dynamic/SymDir/otherlisted.txt";

async fn get_text(url: &str) -> Result<String, String> {
    let req = penny_core::http::Request::get(url).header("User-Agent", UA).timeout(20000);
    let r = penny_core::http::send(req).await.map_err(|e| e.to_string())?;
    if !r.ok() {
        return Err(format!("HTTP {}", r.status));
    }
    Ok(r.text())
}

/// Same rules as the bundled us-symbols.mjs: no test issues, no `$` (preferred series) or `.` (class) symbols.
fn keep(symbol: &str) -> bool {
    !symbol.is_empty() && symbol.len() <= 10 && symbol.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

fn exchange_of(code: &str) -> &'static str {
    match code {
        "N" => "NYSE",
        "P" => "NYSE ARCA",
        "A" => "AMEX",
        "Z" => "CBOE",
        _ => "US",
    }
}

/// nasdaqlisted: Symbol|Security Name|Market Category|Test Issue|...   otherlisted: ACT Symbol|Security Name|Exchange|CQS|ETF|Lot|Test Issue|...
fn parse(nasdaq: &str, other: &str) -> Vec<Value> {
    let mut rows = Vec::new();
    for line in nasdaq.lines().skip(1) {
        let f: Vec<&str> = line.split('|').collect();
        if f.len() < 4 || f[0].starts_with("File Creation") || f[3] == "Y" || !keep(f[0]) {
            continue;
        }
        rows.push(json!({"symbol": f[0], "name": f[1].trim(), "exchange": "NASDAQ"}));
    }
    for line in other.lines().skip(1) {
        let f: Vec<&str> = line.split('|').collect();
        if f.len() < 7 || f[0].starts_with("File Creation") || f[6] == "Y" || !keep(f[0]) {
            continue;
        }
        rows.push(json!({"symbol": f[0], "name": f[1].trim(), "exchange": exchange_of(f[2])}));
    }
    rows
}

async fn directory(file: PathBuf, force: bool) -> Value {
    let saved = read_json(&file);
    let at = saved.as_ref().and_then(|v| v.get("at")).and_then(|v| v.as_f64()).unwrap_or(0.0);
    if !force && saved.is_some() && now_ms() - at < DAY_MS {
        return json!({"ok": true, "data": saved});
    }
    let fresh = match (get_text(NASDAQ).await, get_text(OTHER).await) {
        (Ok(a), Ok(b)) => {
            let rows = parse(&a, &b);
            // a cut-off or error page parses to almost nothing: never replace a good list with it
            if rows.len() > 5000 { Ok(rows) } else { Err(format!("only {} rows", rows.len())) }
        }
        (Err(e), _) | (_, Err(e)) => Err(e),
    };
    match fresh {
        Ok(rows) => {
            let data = json!({"at": now_ms(), "rows": rows});
            if let Some(dir) = file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = write_replace(&file, data.to_string().as_bytes());
            json!({"ok": true, "data": data})
        }
        Err(e) => match saved {
            Some(v) => json!({"ok": true, "stale": true, "data": v}),
            None => json!({"ok": false, "error": {"message": e}}),
        },
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let file = ctx.user_data.join("symbol-directory").join("us.json");
    r.handle("symbols:us-directory", move |c| {
        let file = file.clone();
        async move {
            let p = arg(&c, 0);
            let force = p.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            Ok(directory(file, force).await)
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_both_files() {
        let a = "Symbol|Security Name|Market Category|Test Issue|Financial Status|Round Lot Size|ETF|NextShares\nANT|Anthropic, PBC - Class A Common Stock|Q|N|N|100|N|N\nZXZZT|NASDAQ TEST STOCK|G|Y|N|100|N|N\nFile Creation Time: 1217202618:01|||||||\n";
        let b = "ACT Symbol|Security Name|Exchange|CQS Symbol|ETF|Round Lot Size|Test Issue|NASDAQ Symbol\nBRK.B|Berkshire|N|BRK.B|N|40|N|BRK.B\nSPY|SPDR S&P 500 ETF Trust|P|SPY|Y|40|N|SPY\nFile Creation Time: x|||||||\n";
        let rows = parse(a, b);
        let syms: Vec<&str> = rows.iter().map(|r| r["symbol"].as_str().unwrap()).collect();
        assert_eq!(syms, vec!["ANT", "SPY"]);
        assert_eq!(rows[1]["exchange"], "NYSE ARCA");
    }
}
