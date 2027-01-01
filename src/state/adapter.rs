use super::*;
use crate::introspect;

// Logical projections are independent of catalog equivalence. Each connection
// remains in a read-only snapshot through the last row of the last table.
pub(super) enum Engine {
    Sqlite(SqliteConnection),
    Postgres(PgConnection),
}
type Catalog = Map<String, String>;
const SQLITE_SCHEMA:&str="SELECT type,name,sql FROM sqlite_schema WHERE sql IS NOT NULL AND name NOT GLOB 'sqlite_*' AND name NOT GLOB '_cf_*' AND name <> 'd1_migrations' ORDER BY type,name";

impl Engine {
    pub async fn connect(url: &str) -> Result<Self> {
        if let Some(p) = url.strip_prefix("sqlite:") {
            return Ok(Self::Sqlite(open(Path::new(p)).await?));
        }
        ensure!(
            url.starts_with("postgres://") || url.starts_with("postgresql://"),
            "unsupported database"
        );
        let mut conn = introspect::connect(url).await?;
        sqlx::raw_sql("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET LOCAL row_security=off; SET LOCAL statement_timeout='120s'; SET LOCAL TIME ZONE 'UTC'; SET LOCAL datestyle='ISO, YMD'").execute(&mut conn).await?;
        Ok(Self::Postgres(conn))
    }
    pub fn name(&self) -> &'static str {
        match self {
            Self::Sqlite(_) => "sqlite",
            Self::Postgres(_) => "postgres",
        }
    }
    pub async fn inspect(&mut self, ns: &str) -> Result<(Catalog, String)> {
        ident(ns)?;
        let mut objects = Map::new();
        match self {
            Self::Sqlite(db) => {
                ensure!(
                    sqlx::query("PRAGMA foreign_key_check")
                        .fetch_optional(&mut *db)
                        .await?
                        .is_none(),
                    "foreign key violation"
                );
                ensure!(
                    sqlx::query_scalar::<_, String>("PRAGMA quick_check")
                        .fetch_one(&mut *db)
                        .await?
                        == "ok",
                    "database integrity failure"
                );
                for row in sqlx::query(SQLITE_SCHEMA).fetch_all(db).await? {
                    objects.insert(
                        format!(
                            "{}:{}",
                            row.try_get::<String, _>(0)?,
                            row.try_get::<String, _>(1)?
                        ),
                        sqlite_ddl::fingerprint(&row.try_get::<String, _>(2)?)?,
                    );
                }
                Ok((objects, String::new()))
            }
            Self::Postgres(db) => {
                let mut catalog = introspect::introspect(
                    db,
                    &crate::IntrospectOptions {
                        schemas: Some(vec![ns.into()]),
                        ..Default::default()
                    },
                )
                .await?;
                ensure!(
                    catalog.database_flavor == crate::DatabaseFlavor::Postgres
                        && catalog.schemas.contains(ns),
                    "Postgres schema missing"
                );
                catalog.server_version_num = 0;
                for table in catalog.tables.values_mut() {
                    table.columns.sort_by(|a, b| a.name.cmp(&b.name));
                }
                for (key, value) in serde_json::to_value(catalog)?
                    .as_object()
                    .context("catalog")?
                {
                    if let Some(map) = value.as_object() {
                        for (name, obj) in map {
                            objects.insert(format!("{key}:{name}"), digest(obj)?);
                        }
                    } else {
                        objects.insert(key.clone(), digest(value)?);
                    }
                }
                let bad:bool=sqlx::query_scalar("SELECT EXISTS(
                    SELECT FROM pg_constraint c JOIN pg_class t ON t.oid=c.conrelid
                    JOIN pg_namespace n ON n.oid=t.relnamespace
                    WHERE n.nspname=$1 AND c.contype='f' AND (NOT c.convalidated OR
                    EXISTS (SELECT FROM pg_trigger g WHERE g.tgconstraint=c.oid AND g.tgenabled IN ('D','R'))))").bind(ns).fetch_one(&mut *db).await?;
                ensure!(!bad, "foreign key not validated or disabled");
                // Verify existing rows as well as catalog flags. Pre-existing bad
                // rows can survive a past trigger disable/restore cycle.
                let checks: Vec<String> = sqlx::query_scalar(include_str!("orphans.sql"))
                    .bind(ns)
                    .fetch_all(&mut *db)
                    .await?;
                for check in checks {
                    let orphan: bool = sqlx::query_scalar(AssertSqlSafe(check))
                        .fetch_one(&mut *db)
                        .await?;
                    ensure!(!orphan, "foreign key orphan");
                }
                let access: Vec<String> = sqlx::query_scalar(include_str!("access.sql"))
                    .bind(ns)
                    .fetch_all(db)
                    .await?;
                Ok((objects, digest(&access)?))
            }
        }
    }
    pub async fn has_column(&mut self, ns: &str, t: &str, col: &str) -> Result<bool> {
        Ok(match self{
            Self::Sqlite(db)=>sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo(?) WHERE name=? COLLATE NOCASE)").bind(t).bind(col).fetch_one(db).await?,
            Self::Postgres(db)=>sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_attribute a JOIN pg_class r ON r.oid=a.attrelid JOIN pg_namespace n ON n.oid=r.relnamespace WHERE n.nspname=$1 AND r.relname=$2 AND a.attname=$3 AND NOT a.attisdropped)").bind(ns).bind(t).bind(col).fetch_one(db).await?
        })
    }
    pub async fn primary(&mut self, ns: &str, t: &str) -> Result<Vec<String>> {
        Ok(match self{
 Self::Sqlite(db)=>sqlx::query_scalar("SELECT name FROM pragma_table_xinfo(?) WHERE pk>0 ORDER BY pk").bind(t).fetch_all(db).await?,
 Self::Postgres(db)=>sqlx::query_scalar("SELECT a.attname::text FROM pg_index i JOIN pg_class r ON r.oid=i.indrelid JOIN pg_namespace n ON n.oid=r.relnamespace CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY k(num,pos) JOIN pg_attribute a ON a.attrelid=r.oid AND a.attnum=k.num WHERE i.indisprimary AND i.indisvalid AND k.pos<=i.indnkeyatts AND n.nspname=$1 AND r.relname=$2 ORDER BY k.pos").bind(ns).bind(t).fetch_all(db).await?
 })
    }
    // Keep numeric(38,0) in PostgreSQL through aggregation. A group total
    // may exceed even 128 bits before all its credits have been posted.
    pub async fn check_postings(
        &mut self,
        ns: &str,
        table: &str,
        group: &[String],
        direction: &str,
        amount: &str,
    ) -> Result<()> {
        let Self::Postgres(db) = self else {
            bail!("postings require PostgreSQL")
        };
        for field in [ns, table, direction, amount]
            .into_iter()
            .chain(group.iter().map(String::as_str))
        {
            ident(field)?;
        }
        ensure!(!group.is_empty(), "missing posting group");
        let keys = group
            .iter()
            .map(|k| quoted(k))
            .collect::<Vec<_>>()
            .join(",");
        let nulls = group
            .iter()
            .map(|k| format!("{} IS NULL", quoted(k)))
            .collect::<Vec<_>>()
            .join(" OR ");
        let d = quoted(direction);
        let a = quoted(amount);
        let query = format!("SELECT EXISTS(SELECT 1 FROM {}.{} GROUP BY {keys}
            HAVING {nulls} OR bool_or({a} IS NULL OR {a} <= 0 OR {d} IS NULL OR {d}::text NOT IN ('credit','debit'))
            OR sum(CASE WHEN {d}::text='debit' THEN {a} ELSE -{a} END) <> 0)",quoted(ns),quoted(table));
        let bad: bool = sqlx::query_scalar(AssertSqlSafe(query))
            .fetch_one(db)
            .await?;
        ensure!(!bad, "invalid or unbalanced postings");
        Ok(())
    }
    pub async fn projection(
        &mut self,
        ns: &str,
        t: &str,
        cols: &[(&String, &Kind)],
        exhaustive: bool,
    ) -> Result<String> {
        // Only contract identifiers which passed ident() enter the statement.
        ident(t)?;
        ident(ns)?;
        let mut expressions = Vec::new();
        let target = match self {
            Self::Sqlite(db) => {
                let names: Vec<String> =
                    sqlx::query_scalar("SELECT name FROM pragma_table_xinfo(?)")
                        .bind(t)
                        .fetch_all(db)
                        .await?;
                ensure!(
                    !exhaustive || names.len() == cols.len(),
                    "unmapped SQLite column in {t}"
                );
                for (col, kind) in cols {
                    ensure!(
                        matches!(kind, Kind::Text | Kind::Integer | Kind::Boolean),
                        "PostgreSQL-only type"
                    );
                    ident(col)?;
                    ensure!(names.contains(col), "missing SQLite column {t}.{col}");
                    expressions.push(format!("CAST({} AS TEXT)", quoted(col)));
                }
                expressions.extend(
                    cols.iter()
                        .map(|(col, _)| format!("typeof({})", quoted(col))),
                );
                quoted(t)
            }
            Self::Postgres(db) => {
                let types: Map<String, String> = sqlx::query_as::<_, (String, String)>(
                    "SELECT a.attname::text, CASE WHEN y.typtype='e' THEN 'enum'
                     WHEN y.typnamespace <> 'pg_catalog'::regnamespace THEN 'unsupported'
                     WHEN y.typname='numeric' THEN format_type(a.atttypid,a.atttypmod)
                     ELSE y.typname::text END
                     FROM pg_attribute a JOIN pg_class r ON r.oid=a.attrelid
                     JOIN pg_namespace n ON n.oid=r.relnamespace JOIN pg_type y ON y.oid=a.atttypid
                     WHERE n.nspname=$1 AND r.relname=$2 AND a.attnum>0 AND NOT a.attisdropped
                     AND r.relkind IN ('r','p')",
                )
                .bind(ns)
                .bind(t)
                .fetch_all(db)
                .await?
                .into_iter()
                .collect();
                ensure!(
                    !exhaustive || types.len() == cols.len(),
                    "unmapped Postgres column in {t}"
                );
                for (col, kind) in cols {
                    ident(col)?;
                    let ty = types.get(*col).context("missing PostgreSQL column")?;
                    ensure!(
                        match kind {
                            Kind::Integer => matches!(ty.as_str(), "int2" | "int4" | "int8"),
                            Kind::Boolean => ty == "bool",
                            Kind::Text => matches!(
                                ty.as_str(),
                                "text" | "varchar" | "uuid" | "bpchar" | "enum"
                            ),
                            Kind::Jsonb => ty == "jsonb",
                            Kind::Timestamptz => ty == "timestamptz",
                            Kind::MinorUnits => ty == "numeric(38,0)",
                        },
                        "unsupported PostgreSQL type for {t}.{col}"
                    );
                    expressions.push(format!("{}::text", quoted(col)));
                }
                format!("{}.{}", quoted(ns), quoted(t))
            }
        };
        Ok(format!("SELECT {} FROM {target}", expressions.join(",")))
    }
}

pub async fn schema(url: &str, ns: &str) -> Result<Value> {
    let mut e = Engine::connect(url).await?;
    let (objects, access) = e.inspect(ns).await?;
    Ok(json!({"engine":e.name(),"objects":objects,"access":access}))
}

/// D1 REST is used only for a single read-only catalog statement. Use a
/// consistent provider export for data instead of paging a changing database.
pub async fn d1_schema(account: &str, id: &str, token: &str) -> Result<Value> {
    ensure!(
        [account, id]
            .iter()
            .all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')),
        "invalid D1 identity"
    );
    let url =
        format!("https://api.cloudflare.com/client/v4/accounts/{account}/d1/database/{id}/query");
    let body: Value = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(45))
        .build()?
        .post(url)
        .bearer_auth(token)
        .json(&json!({"sql":SQLITE_SCHEMA}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        body["success"] == true && body["result"][0]["success"] == true,
        "D1 query failed"
    );
    let mut objects = Map::new();
    for row in body["result"][0]["results"]
        .as_array()
        .context("missing D1 result")?
    {
        let key = format!(
            "{}:{}",
            row["type"].as_str().context("type")?,
            row["name"].as_str().context("name")?
        );
        ensure!(
            objects
                .insert(
                    key,
                    sqlite_ddl::fingerprint(row["sql"].as_str().context("definition")?)?
                )
                .is_none(),
            "duplicate catalog object"
        );
    }
    ensure!(!objects.is_empty(), "empty D1 schema");
    Ok(json!({"engine":"sqlite","objects":objects,"access":""}))
}

/// Trusted, reviewed local SQL only. No arbitrary remote SQL or URL input.
pub async fn materialize(path: &Path, files: &[String]) -> Result<()> {
    ensure!(!files.is_empty(), "no SQL provided");
    let mut db = fresh(path).await?;
    sqlx::raw_sql("PRAGMA foreign_keys=ON; BEGIN IMMEDIATE")
        .execute(&mut db)
        .await?;
    for file in files {
        let sql = std::fs::read_to_string(file)?;
        sqlx::raw_sql(AssertSqlSafe(sql)).execute(&mut db).await?;
    }
    ensure!(
        sqlx::query("PRAGMA foreign_key_check")
            .fetch_optional(&mut db)
            .await?
            .is_none(),
        "foreign key violation"
    );
    sqlx::raw_sql("COMMIT").execute(&mut db).await?;
    db.close().await?;
    Ok(())
}
