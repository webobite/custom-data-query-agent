//! Postgres setup. Each service owns one schema and keeps its tables there;
//! no service reads another's tables.
//!
//! The host is chosen by `DATABASE_URL` alone, so Render, Cloud SQL, RDS or a
//! local container all work the same way. Add `?sslmode=require` for hosted
//! databases.

use std::str::FromStr;
use std::time::Duration;

use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::{Connection, PgConnection};

/// Connects to Postgres with `search_path` set to the service's schema,
/// creates the schema if needed and runs the service's migrations in it.
pub async fn connect_and_migrate(
    url: &str,
    schema: &str,
    max_connections: u32,
    migrator: &Migrator,
) -> anyhow::Result<PgPool> {
    anyhow::ensure!(
        !schema.is_empty()
            && schema
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'_'),
        "schema names are lower-case letters and underscores"
    );
    let base = PgConnectOptions::from_str(url)
        .map_err(|_| anyhow::anyhow!("DATABASE_URL is not a valid Postgres URL"))?;

    // The schema must exist before the migrations table is created inside it.
    let mut conn = PgConnection::connect_with(&base).await?;
    // The schema name was checked above to be letters and underscores only.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA IF NOT EXISTS {schema}")))
        .execute(&mut conn)
        .await?;
    conn.close().await?;

    let options = base.options([("search_path", schema)]);
    let pool = PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(options)
        .await?;
    migrator.run(&pool).await?;
    Ok(pool)
}
