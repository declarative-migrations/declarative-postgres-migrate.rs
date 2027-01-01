//! Reviewed, local SQLite rollout. Each call owns one transaction; a committed
//! batch is its own durable checkpoint. No caller-supplied SQL or deletes.
use super::*;
use sqlx::QueryBuilder;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    Reference {
        table: String,
        key: Vec<String>,
        rows: Vec<Map<String, Value>>,
    },
    Expand {
        table: String,
        column: String,
        kind: Kind,
    },
    Backfill {
        table: String,
        column: String,
        value: Value,
        limit: u32,
    },
    Contract {
        table: String,
        column: String,
        value: Value,
        old_readers_retired: bool,
    },
}
fn bind(q: &mut QueryBuilder<sqlx::Sqlite>, v: &Value) -> Result<()> {
    match v {
        Value::String(s) => {
            q.push_bind(s.clone());
        }
        Value::Bool(b) => {
            q.push_bind(*b);
        }
        _ => {
            q.push_bind(v.as_i64().context("expected non-null scalar")?);
        }
    }
    Ok(())
}
pub async fn apply(db_path: &Path, step: &Step, approval: &str) -> Result<u64> {
    ensure!(approval == digest(step)?, "step differs from approval");
    let mut db = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(db_path)
            .foreign_keys(true),
    )
    .await?;
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let table = match step {
        Step::Reference { table, .. }
        | Step::Expand { table, .. }
        | Step::Backfill { table, .. }
        | Step::Contract { table, .. } => table,
    };
    ident(table)?;
    let t = quoted(table);
    let pk: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_xinfo(?) WHERE pk>0 ORDER BY pk")
            .bind(table)
            .fetch_all(&mut *tx)
            .await?;
    ensure!(!pk.is_empty(), "primary key required");
    for k in &pk {
        ident(k)?;
    }
    let keys = pk.iter().map(|k| quoted(k)).collect::<Vec<_>>().join(",");
    let mut affected = 0;
    match step {
        Step::Reference { key, rows, .. } => {
            ensure!(
                key == &pk && !rows.is_empty(),
                "wrong reference key or no rows"
            );
            let mut seen = Set::new();
            for row in rows {
                for name in row.keys() {
                    ident(name)?;
                }
                ensure!(
                    key.iter().all(|k| row.contains_key(k))
                        && seen.insert(digest(&key.iter().map(|k| &row[k]).collect::<Vec<_>>())?),
                    "duplicate/missing reference key"
                );
                let cols = row.keys().map(|k| quoted(k)).collect::<Vec<_>>().join(",");
                let mut q =
                    QueryBuilder::<sqlx::Sqlite>::new(format!("INSERT INTO {t}({cols}) VALUES("));
                for (i, v) in row.values().enumerate() {
                    if i > 0 {
                        q.push(",");
                    }
                    bind(&mut q, v)?;
                }
                q.push(format!(") ON CONFLICT({keys}) DO "));
                let updates: Vec<_> = row
                    .keys()
                    .filter(|c| !key.contains(c))
                    .map(|c| quoted(c))
                    .collect();
                if updates.is_empty() {
                    q.push("NOTHING");
                } else {
                    let set = updates
                        .iter()
                        .map(|c| format!("{c}=excluded.{c}"))
                        .collect::<Vec<_>>()
                        .join(",");
                    let changed = updates
                        .iter()
                        .map(|c| format!("{c} IS NOT excluded.{c}"))
                        .collect::<Vec<_>>()
                        .join(" OR ");
                    q.push(format!("UPDATE SET {set} WHERE {changed}"));
                }
                affected += q.build().execute(&mut *tx).await?.rows_affected();
            }
        }
        Step::Expand { column, kind, .. } => {
            ident(column)?;
            let storage = match kind {
                Kind::Text => "TEXT",
                Kind::Integer | Kind::Boolean => "INTEGER",
                _ => bail!("PostgreSQL-only type"),
            };
            let ty: Option<String> =
                sqlx::query_scalar("SELECT type FROM pragma_table_xinfo(?) WHERE name=?")
                    .bind(table)
                    .bind(column)
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(ty) = ty {
                ensure!(ty == storage, "incompatible existing column");
            } else {
                sqlx::query(AssertSqlSafe(format!(
                    "ALTER TABLE {t} ADD COLUMN {} {storage}",
                    quoted(column)
                )))
                .execute(&mut *tx)
                .await?;
            }
        }
        Step::Backfill {
            column,
            value,
            limit,
            ..
        } => {
            ident(column)?;
            ensure!(
                (1..=10000).contains(limit) && !pk.contains(column),
                "unsafe batch"
            );
            let col = quoted(column);
            let mut q = QueryBuilder::<sqlx::Sqlite>::new(format!("UPDATE {t} SET {col}="));
            bind(&mut q, value)?;
            q.push(format!(" WHERE {col} IS NULL AND ({keys}) IN (SELECT {keys} FROM {t} WHERE {col} IS NULL ORDER BY {keys} LIMIT ")).push_bind(i64::from(*limit)).push(")");
            affected = q.build().execute(&mut *tx).await?.rows_affected();
        }
        Step::Contract {
            column,
            value,
            old_readers_retired,
            ..
        } => {
            ident(column)?;
            ensure!(*old_readers_retired, "old readers still active");
            let col = quoted(column);
            let mut q =
                QueryBuilder::<sqlx::Sqlite>::new(format!("SELECT 1 FROM {t} WHERE {col} IS NOT "));
            bind(&mut q, value)?;
            ensure!(
                q.build().fetch_optional(&mut *tx).await?.is_none(),
                "incomplete backfill"
            );
            // Tighten future writes without rebuilding a populated table.
            for event in ["INSERT", "UPDATE"] {
                let trigger = quoted(&format!("dpm_required_{table}_{column}_{event}"));
                let ddl=format!("CREATE TRIGGER {trigger} BEFORE {event} ON {t} WHEN NEW.{col} IS NULL BEGIN SELECT RAISE(ABORT,'required column'); END");
                let existing: Option<String> = sqlx::query_scalar(
                    "SELECT sql FROM sqlite_schema WHERE type='trigger' AND name=?",
                )
                .bind(&trigger[1..trigger.len() - 1])
                .fetch_optional(&mut *tx)
                .await?;
                if let Some(existing) = existing {
                    ensure!(existing == ddl, "conflicting trigger");
                } else {
                    sqlx::raw_sql(AssertSqlSafe(ddl)).execute(&mut *tx).await?;
                }
            }
        }
    }
    ensure!(
        sqlx::query("PRAGMA foreign_key_check")
            .fetch_optional(&mut *tx)
            .await?
            .is_none(),
        "foreign key violation"
    );
    tx.commit().await?;
    Ok(affected)
}
