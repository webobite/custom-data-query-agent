//! `cdq`: ask the data questions from a terminal.
//!
//! ```text
//! cdq                       # interactive: type questions, `next`, `help`, `exit`
//! cdq ask "How many people work in sales?"
//! cdq sql "SELECT department, count(*) AS n FROM employees GROUP BY department"
//! cdq query '{"filters": {"department": "sales"}}'
//! cdq schema | cdq health | cdq audit --limit 20
//! ```

use std::io::{BufRead, Write};

use cdq_cli::{
    Client, LocalModel, PAGE_SIZE, Page, render_answer, safe_for_terminal,
    safe_for_terminal_keep_lines,
};
use clap::{Parser, Subcommand};
use serde_json::Value;

#[derive(Parser)]
#[command(
    name = "cdq",
    version,
    about = "Ask the data questions in plain language"
)]
struct Cli {
    /// The server's base URL. Also read from QUERY_SERVER_URL.
    #[arg(long, env = "CDQ_API_URL", global = true)]
    url: Option<String>,
    /// The API key, sent as X-API-Key. Also read from QUERY_API_KEY.
    #[arg(long, env = "CDQ_API_KEY", hide_env_values = true, global = true)]
    api_key: Option<String>,
    /// Print the server's JSON instead of a table.
    #[arg(long, global = true)]
    json: bool,
    /// Rows per page, 1 to 100.
    #[arg(long, default_value_t = PAGE_SIZE, global = true)]
    limit: u32,
    /// Write SQL with a model on this machine (Ollama) instead of the
    /// server's model. The server still checks the SQL before running it.
    #[arg(long, global = true)]
    local_model: bool,
    /// The local Ollama server.
    #[arg(
        long,
        env = "OLLAMA_URL",
        default_value = "http://localhost:11434",
        global = true
    )]
    ollama_url: String,
    /// The local model.
    #[arg(long, env = "OLLAMA_MODEL", default_value = "llama3", global = true)]
    ollama_model: String,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Ask one question.
    Ask { question: Vec<String> },
    /// Run one SELECT through the server's SQL guard.
    Sql { sql: Vec<String> },
    /// Send a structured query (the JSON body of /v1/query).
    Query { body: String },
    /// Show the columns and known values.
    Schema,
    /// Check that the server is up.
    Health,
    /// Show recent audit entries (admin keys only).
    Audit {
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// Type questions one after another (the default).
    Repl,
}

struct App {
    client: Client,
    local: Option<LocalModel>,
    json: bool,
    limit: u32,
    last: Option<Page>,
}

impl App {
    fn print(&self, value: &Value) {
        if self.json {
            let text = serde_json::to_string_pretty(value).unwrap_or_default();
            println!("{}", safe_for_terminal_keep_lines(&text));
        } else {
            print!("{}", render_answer(value));
        }
    }

    async fn ask(&mut self, question: &str) -> anyhow::Result<()> {
        let answer = match &self.local {
            Some(model) => {
                let schema = self.client.get("/v1/schema").await?;
                let sql = model.write_sql(&schema, question).await?;
                self.client.sql(&sql, self.limit, 0).await?
            }
            None => self.client.ask(question, self.limit).await?,
        };
        self.last = Page::of(&answer);
        self.print(&answer);
        Ok(())
    }

    async fn sql(&mut self, sql: &str) -> anyhow::Result<()> {
        let answer = self.client.sql(sql, self.limit, 0).await?;
        self.last = Page::of(&answer);
        self.print(&answer);
        Ok(())
    }

    async fn next(&mut self) -> anyhow::Result<()> {
        let Some(page) = self.last.clone().filter(|p| p.has_more) else {
            println!("There are no more results to show.");
            return Ok(());
        };
        let answer = self
            .client
            .sql(&page.sql, self.limit, page.next_offset())
            .await?;
        self.last = Page::of(&answer);
        self.print(&answer);
        Ok(())
    }
}

fn help() {
    println!(
        "Type a question, for example:\n  \
         How many people work in each department?\n  \
         Who joined after March 2023?\n  \
         What is the average project hours in Engineering?\n\n\
         Commands:\n  \
         next        the next page of the last answer\n  \
         sql <SQL>   run one SELECT through the server's guard\n  \
         help        this help\n  \
         exit        quit"
    );
}

async fn repl(app: &mut App) -> anyhow::Result<()> {
    println!("Ask the data a question. Type help for examples, exit to quit.");
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    loop {
        print!("> ");
        std::io::stdout().flush()?;
        let Some(line) = lines.next() else {
            println!();
            return Ok(());
        };
        let line = line?;
        let input = line.trim();
        let lower = input.to_lowercase();
        let result = match lower.as_str() {
            "" => continue,
            "exit" | "quit" => return Ok(()),
            "help" | "?" => {
                help();
                continue;
            }
            "next" | "more" => app.next().await,
            _ if lower.starts_with("sql ") => app.sql(input[4..].trim()).await,
            _ => app.ask(input).await,
        };
        if let Err(err) = result {
            eprintln!("Error: {}", safe_for_terminal(&format!("{err:#}")));
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {}", safe_for_terminal(&format!("{err:#}")));
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    anyhow::ensure!((1..=100).contains(&cli.limit), "--limit must be 1 to 100");
    let raw_url = cli
        .url
        .clone()
        .or_else(|| std::env::var("QUERY_SERVER_URL").ok())
        .unwrap_or_else(|| "http://localhost:8000".into());
    let url = cdq_cli::parse_base_url("CDQ_API_URL", &raw_url)?;
    let api_key = cli
        .api_key
        .clone()
        .or_else(|| std::env::var("QUERY_API_KEY").ok());
    if let Some(warning) = cdq_cli::insecure_transport_warning(&url, api_key.is_some()) {
        eprintln!("Warning: {warning}");
    }
    let local = if cli.local_model {
        let ollama = cdq_cli::parse_base_url("OLLAMA_URL", &cli.ollama_url)?;
        Some(LocalModel::new(ollama, &cli.ollama_model)?)
    } else {
        None
    };
    let mut app = App {
        client: Client::new(url, api_key)?,
        local,
        json: cli.json,
        limit: cli.limit,
        last: None,
    };
    match cli.command.unwrap_or(Command::Repl) {
        Command::Ask { question } => app.ask(&question.join(" ")).await,
        Command::Sql { sql } => app.sql(&sql.join(" ")).await,
        Command::Query { body } => {
            let body: Value = serde_json::from_str(&body)
                .map_err(|_| anyhow::anyhow!("the query must be a JSON object"))?;
            let answer = app.client.post("/v1/query", &body).await?;
            app.print(&answer);
            Ok(())
        }
        Command::Schema => {
            let schema = app.client.get("/v1/schema").await?;
            println!("{}", safe_for_terminal(&serde_json::to_string(&schema)?));
            Ok(())
        }
        Command::Health => {
            let health = app.client.get("/health").await?;
            println!("{}", safe_for_terminal(&health.to_string()));
            Ok(())
        }
        Command::Audit { limit } => {
            let audit = app
                .client
                .get(&format!("/v1/audit?limit={}", limit.clamp(1, 200)))
                .await?;
            println!("{}", safe_for_terminal(&serde_json::to_string(&audit)?));
            Ok(())
        }
        Command::Repl => repl(&mut app).await,
    }
}
