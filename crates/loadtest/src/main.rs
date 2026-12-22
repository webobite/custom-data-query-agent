//! `cdq-load`: the load test behind each stage gate, and a stand-in model.
//!
//! ```text
//! cdq-load run --target http://127.0.0.1:18101,http://127.0.0.1:18102 \
//!     --keys-file keys.txt --rate 50 --duration-secs 120 --report report.json
//! cdq-load stub-model --addr 127.0.0.1:11500 --delay-ms 1500
//! ```
//!
//! `run` sends requests at a fixed rate whatever the answers' speed (an open
//! model, like real users), so a slow server shows up as latency and errors
//! rather than as a lower rate. It mixes `/v1/query`, `/v1/ask` with SQL and
//! `/v1/ask` with a question, spreads them over the gateway copies and keys
//! given, and exits with status 1 when a goal is missed.
//!
//! `stub-model` answers OpenAI-style chat completions with a fixed, safe
//! query after a set delay, so the question path can be tested without a
//! hosted model. Its delay stands in for the model's own time; a real model
//! adds its own instead.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::{Parser, Subcommand};
use rand::Rng;
use rand::seq::IndexedRandom;
use serde_json::{Value, json};
use tokio::sync::Mutex;

#[derive(Parser)]
#[command(name = "cdq-load", about = "Load test for the stage gates")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Sends a mix of requests at a fixed rate and checks the goals.
    Run(RunArgs),
    /// Serves a stand-in model with an OpenAI-compatible chat API.
    StubModel {
        #[arg(long, default_value = "127.0.0.1:11500")]
        addr: String,
        /// How long each answer takes, in milliseconds.
        #[arg(long, default_value_t = 1500)]
        delay_ms: u64,
        /// Up to this much more, at random, in milliseconds.
        #[arg(long, default_value_t = 500)]
        jitter_ms: u64,
    },
}

#[derive(Parser, Clone)]
struct RunArgs {
    /// Gateway base URLs, comma separated; requests are spread over them.
    #[arg(long, value_delimiter = ',', required = true)]
    target: Vec<String>,
    /// A file with one API key per line; requests are spread over them.
    #[arg(long)]
    keys_file: String,
    /// Requests started per second.
    #[arg(long, default_value_t = 50.0)]
    rate: f64,
    /// How long to measure, after the warm-up.
    #[arg(long, default_value_t = 120)]
    duration_secs: u64,
    /// Requests sent before measuring starts; not counted.
    #[arg(long, default_value_t = 10)]
    warmup_secs: u64,
    /// Share of each kind, in percent: query, SQL through ask, questions.
    #[arg(long, default_value = "70,15,15", value_delimiter = ',')]
    mix: Vec<u32>,
    /// Where to write the JSON report.
    #[arg(long)]
    report: Option<String>,
    /// Goal: p95 of /v1/query, in milliseconds.
    #[arg(long, default_value_t = 300.0)]
    p95_query_ms: f64,
    /// Goal: p95 of /v1/ask (both kinds), in milliseconds.
    #[arg(long, default_value_t = 3000.0)]
    p95_ask_ms: f64,
    /// Goal: largest share of failed requests.
    #[arg(long, default_value_t = 0.01)]
    max_error_rate: f64,
    /// Requests allowed in flight before new ones count as failed.
    #[arg(long, default_value_t = 2000)]
    max_in_flight: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Kind {
    Query,
    AskSql,
    AskQuestion,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Query => "query",
            Kind::AskSql => "ask_sql",
            Kind::AskQuestion => "ask_question",
        }
    }
}

#[derive(Default)]
struct Samples {
    ok_ms: Vec<f64>,
    errors: BTreeMap<String, u64>,
}

type Results = Arc<Mutex<BTreeMap<Kind, Samples>>>;

const DEPARTMENTS: [&str; 4] = ["Engineering", "Marketing", "Sales", "HR"];
const STATUSES: [&str; 2] = ["active", "inactive"];
const SQL: [&str; 4] = [
    "SELECT department, count(*) AS n FROM employees GROUP BY department ORDER BY n DESC",
    "SELECT role, avg(project_hours) AS hours FROM employees GROUP BY role",
    "SELECT id, department, status FROM employees WHERE status = 'active' ORDER BY id",
    "SELECT count(*) AS n FROM employees WHERE project_hours > 100",
];
const QUESTIONS: [&str; 4] = [
    "How many people are in each department?",
    "What is the average project hours by role?",
    "Which employees are active?",
    "How many people logged more than 100 project hours?",
];

fn query_body(rng: &mut impl Rng) -> Value {
    let mut body = json!({ "limit": 20 });
    match rng.random_range(0..4) {
        0 => body["filters"] = json!({ "department": DEPARTMENTS.choose(rng).unwrap() }),
        1 => body["filters"] = json!({ "status": STATUSES.choose(rng).unwrap() }),
        2 => body["ranges"] = json!({ "project_hours": { "gte": rng.random_range(0..20) * 10 } }),
        _ => {
            body["sort"] = json!({ "field": "project_hours", "order": "desc" });
            body["offset"] = json!(rng.random_range(0..3) * 5);
        }
    }
    body
}

fn pick_kind(rng: &mut impl Rng, mix: &[u32]) -> Kind {
    let total: u32 = mix.iter().sum::<u32>().max(1);
    let r = rng.random_range(0..total);
    let query = mix.first().copied().unwrap_or(100);
    let sql = mix.get(1).copied().unwrap_or(0);
    if r < query {
        Kind::Query
    } else if r < query + sql {
        Kind::AskSql
    } else {
        Kind::AskQuestion
    }
}

async fn one(
    client: &reqwest::Client,
    target: &str,
    key: &str,
    kind: Kind,
    body: Value,
) -> Result<(), String> {
    let path = match kind {
        Kind::Query => "/v1/query",
        Kind::AskSql | Kind::AskQuestion => "/v1/ask",
    };
    let response = client
        .post(format!("{target}{path}"))
        .header("x-api-key", key)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "timeout".to_string()
            } else {
                "connection".to_string()
            }
        })?;
    let status = response.status();
    let bytes = response.bytes().await.map_err(|_| "body".to_string())?;
    if !status.is_success() {
        return Err(format!("http {}", status.as_u16()));
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| "not json".to_string())?;
    // An answer without rows is a failure for every kind sent here.
    let rows = value
        .get("data")
        .or_else(|| value.get("rows"))
        .and_then(Value::as_array);
    if rows.is_none() {
        return Err("no rows in answer".to_string());
    }
    Ok(())
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let rank = (p / 100.0 * (sorted.len() as f64 - 1.0)).round() as usize;
    sorted[rank.min(sorted.len() - 1)]
}

async fn run(args: RunArgs) -> anyhow::Result<bool> {
    let keys: Vec<String> = std::fs::read_to_string(&args.keys_file)
        .with_context(|| format!("reading {}", args.keys_file))?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    anyhow::ensure!(!keys.is_empty(), "the keys file has no keys");
    anyhow::ensure!(args.rate > 0.0, "--rate must be above 0");
    let targets: Vec<String> = args
        .target
        .iter()
        .map(|t| t.trim_end_matches('/').to_string())
        .collect();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(256)
        .no_proxy()
        .build()?;
    let results: Results = Arc::default();
    let in_flight = Arc::new(AtomicU64::new(0));
    let keys = Arc::new(keys);
    let targets = Arc::new(targets);

    let interval = Duration::from_secs_f64(1.0 / args.rate);
    let warmup = Duration::from_secs(args.warmup_secs);
    let total = warmup + Duration::from_secs(args.duration_secs);
    let started = Instant::now();
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    let mut sent: u64 = 0;
    let mut tasks = tokio::task::JoinSet::new();
    eprintln!(
        "sending {} requests a second for {}s (+{}s warm-up) over {} gateway(s) and {} key(s)",
        args.rate,
        args.duration_secs,
        args.warmup_secs,
        targets.len(),
        keys.len()
    );
    while started.elapsed() < total {
        ticker.tick().await;
        let measured = started.elapsed() >= warmup;
        let (kind, body, target, key) = {
            let mut rng = rand::rng();
            let kind = pick_kind(&mut rng, &args.mix);
            let body = match kind {
                Kind::Query => query_body(&mut rng),
                Kind::AskSql => json!({ "sql": SQL.choose(&mut rng).unwrap(), "limit": 50 }),
                Kind::AskQuestion => {
                    json!({ "question": QUESTIONS.choose(&mut rng).unwrap(), "limit": 50 })
                }
            };
            let target = targets.choose(&mut rng).unwrap().clone();
            let key = keys.choose(&mut rng).unwrap().clone();
            (kind, body, target, key)
        };
        if measured {
            sent += 1;
        }
        if in_flight.load(Ordering::Relaxed) >= args.max_in_flight {
            if measured {
                let mut r = results.lock().await;
                *r.entry(kind)
                    .or_default()
                    .errors
                    .entry("client overloaded".into())
                    .or_default() += 1;
            }
            continue;
        }
        in_flight.fetch_add(1, Ordering::Relaxed);
        let client = client.clone();
        let results = results.clone();
        let in_flight = in_flight.clone();
        tasks.spawn(async move {
            let t0 = Instant::now();
            let outcome = one(&client, &target, &key, kind, body).await;
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            in_flight.fetch_sub(1, Ordering::Relaxed);
            if measured {
                let mut r = results.lock().await;
                let s = r.entry(kind).or_default();
                match outcome {
                    Ok(()) => s.ok_ms.push(ms),
                    Err(e) => *s.errors.entry(e).or_default() += 1,
                }
            }
        });
        while tasks.try_join_next().is_some() {}
    }
    let send_secs = started.elapsed().saturating_sub(warmup).as_secs_f64();
    while tasks.join_next().await.is_some() {}

    let mut results = results.lock().await;
    let mut report = json!({
        "rate_per_second": args.rate,
        "achieved_rate_per_second": sent as f64 / send_secs.max(0.001),
        "duration_secs": args.duration_secs,
        "gateways": targets.len(),
        "keys": keys.len(),
        "kinds": {},
    });
    let mut all = 0u64;
    let mut failed = 0u64;
    let mut ask_ms: Vec<f64> = Vec::new();
    let mut query_p95 = f64::NAN;
    for (kind, s) in results.iter_mut() {
        s.ok_ms.sort_by(f64::total_cmp);
        let errors: u64 = s.errors.values().sum();
        all += s.ok_ms.len() as u64 + errors;
        failed += errors;
        if *kind == Kind::Query {
            query_p95 = percentile(&s.ok_ms, 95.0);
        } else {
            ask_ms.extend(&s.ok_ms);
        }
        report["kinds"][kind.name()] = json!({
            "ok": s.ok_ms.len(),
            "failed": errors,
            "errors": s.errors,
            "p50_ms": percentile(&s.ok_ms, 50.0),
            "p95_ms": percentile(&s.ok_ms, 95.0),
            "p99_ms": percentile(&s.ok_ms, 99.0),
            "max_ms": s.ok_ms.last().copied().unwrap_or(f64::NAN),
        });
    }
    ask_ms.sort_by(f64::total_cmp);
    let ask_p95 = percentile(&ask_ms, 95.0);
    let error_rate = if all == 0 {
        1.0
    } else {
        failed as f64 / all as f64
    };
    let checks = [
        (
            "p95 /v1/query",
            query_p95.is_nan() || query_p95 < args.p95_query_ms,
            format!("{query_p95:.1} ms (goal under {} ms)", args.p95_query_ms),
        ),
        (
            "p95 /v1/ask",
            ask_p95.is_nan() || ask_p95 < args.p95_ask_ms,
            format!("{ask_p95:.1} ms (goal under {} ms)", args.p95_ask_ms),
        ),
        (
            "errors",
            error_rate <= args.max_error_rate,
            format!(
                "{failed} of {all}, {:.2}% (goal at most {:.2}%)",
                error_rate * 100.0,
                args.max_error_rate * 100.0
            ),
        ),
    ];
    let passed = all > 0 && checks.iter().all(|c| c.1);
    report["goals"] = checks
        .iter()
        .map(|(name, ok, detail)| json!({ "goal": name, "met": ok, "result": detail }))
        .collect();
    report["passed"] = json!(passed);

    println!(
        "\n{:<14} {:>7} {:>7} {:>9} {:>9} {:>9}",
        "kind", "ok", "failed", "p50 ms", "p95 ms", "p99 ms"
    );
    for (kind, s) in results.iter() {
        println!(
            "{:<14} {:>7} {:>7} {:>9.1} {:>9.1} {:>9.1}",
            kind.name(),
            s.ok_ms.len(),
            s.errors.values().sum::<u64>(),
            percentile(&s.ok_ms, 50.0),
            percentile(&s.ok_ms, 95.0),
            percentile(&s.ok_ms, 99.0)
        );
        for (e, n) in &s.errors {
            println!("    {n} x {e}");
        }
    }
    println!(
        "\nachieved {:.1} requests a second",
        report["achieved_rate_per_second"].as_f64().unwrap_or(0.0)
    );
    for (name, ok, detail) in &checks {
        println!("{} {name}: {detail}", if *ok { "PASS" } else { "FAIL" });
    }
    if let Some(path) = &args.report {
        std::fs::write(path, serde_json::to_string_pretty(&report)?)?;
        eprintln!("report written to {path}");
    }
    Ok(passed)
}

async fn stub_model(addr: String, delay_ms: u64, jitter_ms: u64) -> anyhow::Result<()> {
    let counter = Arc::new(AtomicU64::new(0));
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(req): axum::Json<Value>| {
            let counter = counter.clone();
            async move {
                let jitter = if jitter_ms == 0 {
                    0
                } else {
                    rand::rng().random_range(0..=jitter_ms)
                };
                tokio::time::sleep(Duration::from_millis(delay_ms + jitter)).await;
                // Answer with the query that fits the question, or a safe
                // default; the ask service checks it like any model's.
                let question = req
                    .pointer("/messages/1/content")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let i = QUESTIONS
                    .iter()
                    .position(|q| question.contains(q))
                    .unwrap_or(0);
                counter.fetch_add(1, Ordering::Relaxed);
                axum::Json(json!({
                    "id": "stub",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "finish_reason": "stop",
                        "message": { "role": "assistant", "content": SQL[i] }
                    }]
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    eprintln!("stand-in model on http://{addr}/v1 ({delay_ms} ms + up to {jitter_ms} ms)");
    axum::serve(listener, app).await?;
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Run(args) => {
            let passed = run(args).await?;
            if !passed {
                std::process::exit(1);
            }
            Ok(())
        }
        Command::StubModel {
            addr,
            delay_ms,
            jitter_ms,
        } => stub_model(addr, delay_ms, jitter_ms).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles() {
        let v: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile(&v, 50.0), 51.0);
        assert_eq!(percentile(&v, 95.0), 95.0);
        assert!(percentile(&[], 95.0).is_nan());
    }

    #[test]
    fn mix_follows_the_shares() {
        let mut rng = rand::rng();
        let mut counts = BTreeMap::new();
        for _ in 0..10_000 {
            *counts
                .entry(pick_kind(&mut rng, &[70, 15, 15]))
                .or_insert(0u32) += 1;
        }
        assert!((6_600..7_400).contains(&counts[&Kind::Query]));
        assert!(counts[&Kind::AskSql] > 1_000 && counts[&Kind::AskQuestion] > 1_000);
    }
}
