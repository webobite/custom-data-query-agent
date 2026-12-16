//! `cdq-gateway`: runs the gateway, or manages API keys.
//!
//! ```text
//! cdq-gateway                      # serve (the default)
//! cdq-gateway migrate              # create or update the gateway's tables
//! cdq-gateway keys create --user alice --scopes read,run [--tenant acme] [--label laptop]
//! cdq-gateway keys list [--tenant acme]
//! cdq-gateway keys revoke <key id>
//! ```

use cdq_common::internal_auth::{InternalKey, parse_scopes};
use cdq_common::tenancy::{TenancyMode, is_valid_tenant_id};
use cdq_gateway::Settings;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "cdq-gateway", version, about = "The custom data query gateway")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the HTTP API (the default).
    Serve,
    /// Create or update the gateway's tables, then exit.
    Migrate,
    /// Manage per-user API keys. Needs DATABASE_URL.
    #[command(subcommand)]
    Keys(KeysCommand),
}

#[derive(Subcommand)]
enum KeysCommand {
    /// Create a key. It is printed once and never stored in plain text.
    Create {
        /// The user the key belongs to. Created if new.
        #[arg(long)]
        user: String,
        /// The tenant. Defaults to DEFAULT_TENANT. Created if new.
        #[arg(long)]
        tenant: Option<String>,
        /// Comma-separated: read, run, admin.
        #[arg(long, default_value = "read")]
        scopes: String,
        /// A note to tell keys apart, such as a device name.
        #[arg(long, default_value = "")]
        label: String,
    },
    /// List keys, without their secrets.
    List {
        #[arg(long)]
        tenant: Option<String>,
    },
    /// Revoke a key by its id (the part after `cdq_`).
    Revoke { key_id: String },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    cdq_common::telemetry::init("gateway");
    cdq_common::telemetry::serve_metrics_from_env()?;
    let settings = Settings::from_env()?;
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            let key = InternalKey::from_env()?;
            let listener = tokio::net::TcpListener::bind(&settings.bind).await?;
            tracing::info!(addr = %settings.bind, "gateway listening");
            let result =
                cdq_gateway::serve(settings, key, listener, cdq_common::shutdown::signal()).await;
            cdq_common::telemetry::shutdown();
            result
        }
        Command::Migrate => {
            cdq_gateway::open_database(&settings).await?;
            println!("gateway tables are up to date");
            Ok(())
        }
        Command::Keys(cmd) => keys(settings, cmd).await,
    }
}

async fn keys(settings: Settings, cmd: KeysCommand) -> anyhow::Result<()> {
    let pool = cdq_gateway::open_database(&settings).await?;
    let default_tenant = settings.tenancy.default_tenant.clone();
    match cmd {
        KeysCommand::Create {
            user,
            tenant,
            scopes,
            label,
        } => {
            let tenant = tenant.unwrap_or(default_tenant.clone());
            anyhow::ensure!(
                is_valid_tenant_id(&tenant),
                "tenant ids are 1 to 63 lower-case letters, digits or dashes"
            );
            anyhow::ensure!(
                settings.tenancy.mode == TenancyMode::Multi || tenant == default_tenant,
                "TENANCY_MODE is single, so keys belong to {default_tenant}"
            );
            let user = user.trim();
            anyhow::ensure!(
                !user.is_empty() && user.chars().count() <= 100,
                "user names are 1 to 100 characters"
            );
            let scopes = parse_scopes(&scopes).map_err(anyhow::Error::msg)?;
            let scope_names: Vec<String> = scopes.iter().map(ToString::to_string).collect();
            let new_key = cdq_gateway::generate_key()?;

            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO tenants (id, name) VALUES ($1, $1) ON CONFLICT (id) DO NOTHING",
            )
            .bind(&tenant)
            .execute(&mut *tx)
            .await?;
            let (user_id,): (uuid::Uuid,) = sqlx::query_as(
                "INSERT INTO users (id, tenant_id, name) VALUES ($1, $2, $3) \
                 ON CONFLICT (tenant_id, name) DO UPDATE SET name = EXCLUDED.name \
                 RETURNING id",
            )
            .bind(uuid::Uuid::now_v7())
            .bind(&tenant)
            .bind(user)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO api_keys (key_id, tenant_id, user_id, label, hash, scopes) \
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(&new_key.key_id)
            .bind(&tenant)
            .bind(user_id)
            .bind(&label)
            .bind(&new_key.hash)
            .bind(&scope_names)
            .execute(&mut *tx)
            .await?;
            audit(&mut tx, &tenant, "key.create", &new_key.key_id).await?;
            tx.commit().await?;

            eprintln!(
                "Created key {} for {user} in {tenant} with scopes {}.",
                new_key.key_id,
                scope_names.join(",")
            );
            eprintln!("Copy it now; it is not shown again:");
            println!("{}", new_key.key);
        }
        KeysCommand::List { tenant } => {
            let rows: Vec<KeyRow> = sqlx::query_as(
                "SELECT k.key_id, k.tenant_id, u.name, k.label, k.scopes, \
                            to_char(k.created_at, 'YYYY-MM-DD HH24:MI'), \
                            to_char(k.revoked_at, 'YYYY-MM-DD HH24:MI') \
                     FROM api_keys k JOIN users u ON u.id = k.user_id \
                     WHERE $1::text IS NULL OR k.tenant_id = $1 \
                     ORDER BY k.created_at",
            )
            .bind(tenant)
            .fetch_all(&pool)
            .await?;
            println!(
                "KEY ID        TENANT          USER            SCOPES          CREATED           STATE    LABEL"
            );
            for (id, tenant, user, label, scopes, created, revoked) in rows {
                println!(
                    "{id:<13} {tenant:<15} {user:<15} {:<15} {created:<17} {:<8} {label}",
                    scopes.join(","),
                    if revoked.is_some() {
                        "revoked"
                    } else {
                        "active"
                    }
                );
            }
        }
        KeysCommand::Revoke { key_id } => {
            let mut tx = pool.begin().await?;
            let row: Option<(String,)> = sqlx::query_as(
                "UPDATE api_keys SET revoked_at = now() \
                 WHERE key_id = $1 AND revoked_at IS NULL RETURNING tenant_id",
            )
            .bind(&key_id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((tenant,)) = row else {
                anyhow::bail!("no active key with id {key_id}");
            };
            audit(&mut tx, &tenant, "key.revoke", &key_id).await?;
            tx.commit().await?;
            println!("Revoked key {key_id}. Running gateways stop accepting it within 60 seconds.");
        }
    }
    Ok(())
}

/// key id, tenant, user, label, scopes, created, revoked.
type KeyRow = (
    String,
    String,
    String,
    String,
    Vec<String>,
    String,
    Option<String>,
);

async fn audit(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant: &str,
    action: &str,
    target: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO audit_log (tenant_id, actor, action, target) VALUES ($1, 'cli', $2, $3)",
    )
    .bind(tenant)
    .bind(action)
    .bind(target)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
