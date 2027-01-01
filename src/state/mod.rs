//! Product-scoped, value-redacted snapshots. Only explicitly declared projections
//! participate in row equivalence. The enclosing schema is checked separately.
#![forbid(unsafe_code)]
use anyhow::{bail, ensure, Context, Result};
use futures_util::TryStreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, Connection, PgConnection, Row, SqliteConnection};
use std::{
    collections::{BTreeMap as Map, BTreeSet as Set},
    path::Path,
};
mod adapter;
mod compare;
pub mod rollout;
mod sqlite_ddl;
use adapter::Engine;
pub use adapter::{d1_schema, materialize, schema};
pub use compare::{compare, verify_rows, After, Before, Desired, Receipt};

#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Contract {
    pub product: String,
    pub schema: String,
    pub tables: Map<String, Table>,
    #[serde(default)]
    pub invariants: Vec<Invariant>,
}
#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Table {
    pub key: Vec<String>,
    pub columns: Map<String, Kind>,
    #[serde(default)]
    pub min_rows: u64,
    #[serde(default)]
    pub exhaustive: bool,
    // A newly added column must have exactly this value for every pre-existing key.
    #[serde(default)]
    pub add: Map<String, Value>,
}
#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Text,
    Integer,
    Boolean,
    Jsonb,
    MinorUnits,
    Timestamptz,
}
#[derive(Deserialize, Serialize, Debug)]
#[serde(tag = "rule", rename_all = "snake_case", deny_unknown_fields)]
pub enum Invariant {
    Required {
        table: String,
        column: String,
    },
    Nonnegative {
        table: String,
        column: String,
    },
    OneOf {
        table: String,
        column: String,
        values: Vec<Value>,
    },
    Balanced {
        table: String,
        group: Vec<String>,
        amount: String,
    },
    Postings {
        table: String,
        group: Vec<String>,
        direction: String,
        amount: String,
    },
}
fn ident(s: &str) -> Result<()> {
    ensure!(
        !s.is_empty()
            && s.len() <= 63
            && s.bytes().enumerate().all(|(i, c)| c.is_ascii_alphabetic()
                || c == b'_'
                || (i > 0 && c.is_ascii_digit())),
        "invalid identifier"
    );
    Ok(())
}
fn quoted(s: &str) -> String {
    format!("\"{s}\"")
}
pub fn digest(v: &impl Serialize) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(v)?)))
}
impl Contract {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let c: Self = serde_json::from_slice(bytes)?;
        ident(&c.schema)?;
        ensure!(!c.product.is_empty() && !c.tables.is_empty(), "empty scope");
        for (name, t) in &c.tables {
            ident(name)?;
            ensure!(
                !t.key.is_empty() && t.key.iter().collect::<Set<_>>().len() == t.key.len(),
                "missing or duplicate key"
            );
            for n in t.columns.keys() {
                ident(n)?;
            }
            for k in &t.key {
                ensure!(
                    t.columns.contains_key(k) && !t.add.contains_key(k),
                    "key outside preserved projection"
                );
            }
            for (k, v) in &t.add {
                ensure!(
                    t.columns.get(k).is_some_and(|kind| kind.accepts(v)),
                    "invalid added column"
                );
            }
        }
        for rule in &c.invariants {
            let (name, col) = match rule {
                Invariant::Required { table, column }
                | Invariant::Nonnegative { table, column }
                | Invariant::OneOf { table, column, .. } => (table, column),
                Invariant::Balanced { table, amount, .. }
                | Invariant::Postings { table, amount, .. } => (table, amount),
            };
            let t = c.tables.get(name).context("unknown rule table")?;
            let kind = t.columns.get(col).context("unknown rule column")?;
            match rule {
                Invariant::Postings {
                    group, direction, ..
                } => ensure!(
                    *kind == Kind::MinorUnits
                        && t.columns.get(direction) == Some(&Kind::Text)
                        && !group.is_empty()
                        && group.iter().all(|x| t.columns.contains_key(x)),
                    "invalid posting rule"
                ),
                Invariant::Balanced { group, .. } => ensure!(
                    *kind == Kind::Integer
                        && !group.is_empty()
                        && group.iter().all(|x| t.columns.contains_key(x)),
                    "invalid balance rule"
                ),
                Invariant::Nonnegative { .. } => {
                    ensure!(*kind == Kind::Integer, "expected integer")
                }
                Invariant::OneOf { values, .. } => ensure!(
                    !values.is_empty() && values.iter().all(|x| kind.accepts(x)),
                    "invalid domain"
                ),
                _ => {}
            }
        }
        Ok(c)
    }
}
impl Kind {
    fn accepts(self, x: &Value) -> bool {
        match self {
            Self::Text => x.is_string(),
            Self::Integer => x.is_i64(),
            Self::Boolean => x.is_boolean(),
            Self::Jsonb | Self::MinorUnits | Self::Timestamptz => false,
        }
    }
    fn decode(self, x: Option<String>) -> Result<Value> {
        let Some(x) = x else { return Ok(Value::Null) };
        Ok(match self {
            Self::Text | Self::Jsonb | Self::Timestamptz => Value::String(x),
            Self::MinorUnits => {
                ensure!(
                    !x.is_empty() && x.len() <= 38 && x.bytes().all(|c| c.is_ascii_digit()),
                    "invalid minor units"
                );
                Value::String(x)
            }
            Self::Integer => Value::from(x.parse::<i64>().context("invalid integer")?),
            Self::Boolean => Value::Bool(match x.as_str() {
                "true" | "1" => true,
                "false" | "0" => false,
                _ => bail!("invalid boolean"),
            }),
        })
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Header {
    before: bool,
    version: u8,
    contract: String,
    watermark: String,
    engine: String,
    catalog: Map<String, String>,
    access: String,
    keys: Map<String, Vec<String>>,
    rows: Map<String, u64>,
}
pub(crate) async fn open(path: &Path) -> Result<SqliteConnection> {
    let opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .immutable(false);
    let mut db = SqliteConnection::connect_with(&opts).await?;
    sqlx::raw_sql("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; BEGIN")
        .execute(&mut db)
        .await?;
    Ok(db)
}
pub(crate) fn reserve(path: &Path) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?;
    Ok(())
}
pub(crate) async fn fresh(path: &Path) -> Result<SqliteConnection> {
    reserve(path)?;
    Ok(
        SqliteConnection::connect_with(&sqlx::sqlite::SqliteConnectOptions::new().filename(path))
            .await?,
    )
}

/// The only writes during capture go to a newly created evidence file.
/// Caller attests a shared cut for replicas (or a single reviewed migration run).
pub async fn capture(
    c: &Contract,
    url: &str,
    watermark: &str,
    path: &Path,
    before: bool,
) -> Result<()> {
    ensure!(!watermark.trim().is_empty(), "missing snapshot boundary");
    let mut source = Engine::connect(url).await?;
    let (catalog, access) = source.inspect(&c.schema).await?;
    let mut header = Header {
        before,
        version: 1,
        contract: digest(c)?,
        watermark: digest(&watermark)?,
        engine: source.name().into(),
        catalog,
        access,
        keys: Map::new(),
        rows: Map::new(),
    };
    let mut db = fresh(path).await?;
    sqlx::raw_sql("PRAGMA cache_size=-4096; BEGIN;
 CREATE TABLE evidence(t TEXT,k TEXT,v TEXT NOT NULL,PRIMARY KEY(t,k)) WITHOUT ROWID;
 CREATE TABLE metadata(header TEXT NOT NULL);
 CREATE TEMP TABLE totals(r INTEGER,g TEXT,v INTEGER NOT NULL CHECK(typeof(v)='integer'),PRIMARY KEY(r,g)) WITHOUT ROWID;").execute(&mut db).await?;
    for (name, t) in &c.tables {
        let key = source.primary(&c.schema, name).await?;
        ensure!(key == t.key, "primary key mismatch in {name}");
        header.keys.insert(name.clone(), key);
        if before {
            for column in t.add.keys() {
                ensure!(
                    !source.has_column(&c.schema, name, column).await?,
                    "added column already exists"
                );
            }
        }
        let cols: Vec<_> = t
            .columns
            .iter()
            .filter(|(n, _)| !before || !t.add.contains_key(*n))
            .collect();
        let query = source
            .projection(&c.schema, name, &cols, t.exhaustive)
            .await?;
        for rule in &c.invariants {
            if let Invariant::Postings {
                table,
                group,
                direction,
                amount,
            } = rule
            {
                if table == name {
                    source
                        .check_postings(&c.schema, name, group, direction, amount)
                        .await?;
                }
            }
        }
        let sqlite = matches!(source, Engine::Sqlite(_));
        let mut n = 0;
        macro_rules! scan {
            ($conn:expr) => {{
                let mut stream = sqlx::query(AssertSqlSafe(query)).fetch($conn);
                while let Some(row) = stream.try_next().await? {
                    let mut fields = Map::new();
                    for (i, (col, kind)) in cols.iter().enumerate() {
                        if sqlite {
                            let actual: String = row.try_get(i + cols.len())?;
                            let expected = if **kind == Kind::Text {
                                "text"
                            } else {
                                "integer"
                            };
                            ensure!(
                                actual == "null" || actual == expected,
                                "invalid SQLite storage class in {name}.{col}"
                            );
                        }
                        fields.insert(
                            (*col).clone(),
                            kind.decode(row.try_get::<Option<String>, _>(i)?)?,
                        );
                    }
                    record(&mut db, c, name, t, fields).await?;
                    n += 1;
                }
            }};
        }
        match &mut source {
            Engine::Sqlite(conn) => scan!(conn),
            Engine::Postgres(conn) => scan!(conn),
        }
        ensure!(n >= t.min_rows, "too few rows in {name}");
        header.rows.insert(name.clone(), n);
    }
    let bad: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM totals WHERE v<>0)")
        .fetch_one(&mut db)
        .await?;
    ensure!(!bad, "unbalanced group");
    sqlx::query("INSERT INTO metadata VALUES(?)")
        .bind(serde_json::to_string(&header)?)
        .execute(&mut db)
        .await?;
    sqlx::raw_sql("COMMIT").execute(&mut db).await?;
    db.close().await?;
    Ok(())
}

async fn record(
    db: &mut SqliteConnection,
    c: &Contract,
    name: &str,
    t: &Table,
    mut fields: Map<String, Value>,
) -> Result<()> {
    // Substitute only declared new defaults on the before side. The after side
    // always reads the actual column, including NULLs.
    for (col, val) in &t.add {
        fields.entry(col.clone()).or_insert_with(|| val.clone());
    }
    let key: Vec<_> = t.key.iter().map(|k| &fields[k]).collect();
    ensure!(key.iter().all(|v| !v.is_null()), "null primary key");
    for (i, rule) in c.invariants.iter().enumerate() {
        let pass = match rule {
            Invariant::Required { table, column } if table == name => !fields[column].is_null(),
            Invariant::Nonnegative { table, column } if table == name => {
                fields[column].as_i64().is_some_and(|v| v >= 0)
            }
            Invariant::OneOf {
                table,
                column,
                values,
            } if table == name => values.contains(&fields[column]),
            Invariant::Balanced {
                table,
                group,
                amount,
            } if table == name => {
                let g: Vec<_> = group.iter().map(|k| &fields[k]).collect();
                ensure!(g.iter().all(|v| !v.is_null()), "null balance grouping key");
                let amount = fields[amount].as_i64().context("null amount")?;
                sqlx::query("INSERT INTO totals VALUES(?,?,?) ON CONFLICT(r,g) DO UPDATE SET v=v+excluded.v")
 .bind(i as i64).bind(digest(&g)?).bind(amount).execute(&mut *db).await?;
                true
            }
            _ => true,
        };
        ensure!(pass, "invariant {i} failed on {name}");
    }
    let key = digest(&(name, key))?;
    let cells: Map<_, _> = fields
        .iter()
        .map(|(col, value)| {
            Ok((
                col,
                if value.is_null() {
                    None
                } else {
                    Some(digest(&(name, col, t.columns[col], value))?)
                },
            ))
        })
        .collect::<Result<_>>()?;
    sqlx::query("INSERT INTO evidence VALUES(?,?,?)")
        .bind(name)
        .bind(key)
        .bind(serde_json::to_string(&cells)?)
        .execute(db)
        .await?;
    Ok(())
}
