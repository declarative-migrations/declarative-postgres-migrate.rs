use anyhow::Result;
use dpm::state::{rollout::*, *};
use serde_json::{json, Value};
use sqlx::{Connection, SqliteConnection};
use std::path::Path;
async fn exec(path: &Path, sql: &'static str) -> Result<()> {
    let mut db = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true),
    )
    .await?;
    sqlx::raw_sql(sql).execute(&mut db).await?;
    db.close().await?;
    Ok(())
}
fn url(p: &Path) -> String {
    format!("sqlite:{}", p.display())
}
async fn run(p: &Path, s: Value) -> Result<u64> {
    let step: Step = serde_json::from_value(s)?;
    apply(p, &step, &digest(&step)?).await
}

#[tokio::test]
async fn interrupted_backfill_resume_and_field_diff() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let p = tmp.path().join("data");
    let u = url(&p);
    let a = tmp.path().join("left");
    let b = tmp.path().join("right");
    let c=Contract::parse(br#"{"product":"zed","schema":"public","tables":{"packages":{"key":["org","name"],"columns":{"org":"text","name":"text","description":"text","visibility":"text"},"add":{"visibility":"public"}}}}"#)?;
    exec(&p,"CREATE TABLE packages(org TEXT,name TEXT,description TEXT,PRIMARY KEY(org,name)) STRICT; INSERT INTO packages VALUES('t','a',NULL),('t','b','private string');").await?;
    capture(&c, &u, "cut", &a, true).await?;
    let expand = json!({"phase":"expand","table":"packages","column":"visibility","kind":"text"});
    run(&p, expand.clone()).await?;
    run(&p, expand).await?;
    assert!(capture(&c, &u, "cut", &tmp.path().join("late"), true)
        .await
        .is_err());
    let fill = json!({"phase":"backfill","table":"packages","column":"visibility","value":"public","limit":1});
    let contract = json!({"phase":"contract","table":"packages","column":"visibility","value":"public","old_readers_retired":true});
    assert_eq!(run(&p, fill.clone()).await?, 1);
    assert!(run(&p, contract.clone()).await.is_err());
    assert_eq!(run(&p, fill.clone()).await?, 1);
    assert_eq!(run(&p, fill).await?, 0);
    run(&p, contract.clone()).await?;
    run(&p, contract).await?;
    assert!(exec(&p, "UPDATE packages SET visibility=NULL")
        .await
        .is_err());
    let target = schema(&u, "public").await?;
    capture(&c, &u, "cut", &b, false).await?;
    assert!(
        compare(&c, Before(&a), After(&b), Desired(&target))
            .await?
            .passed
    );
    assert!(compare(&c, Before(&b), After(&a), Desired(&target))
        .await
        .is_err());
    exec(&p,"UPDATE packages SET description='secret' WHERE name='b'; DELETE FROM packages WHERE name='a'; INSERT INTO packages VALUES('t','c',NULL,'public'); CREATE INDEX extra ON packages(name);").await?;
    let d = tmp.path().join("drift");
    capture(&c, &u, "cut", &d, false).await?;
    let r = compare(&c, Before(&a), After(&d), Desired(&target)).await?;
    assert!(!r.passed);
    assert_eq!(r.schema_drift, ["index:extra"]);
    let doc = serde_json::to_value(&r)?;
    assert!(!doc.to_string().contains("secret"));
    let diff = &doc["tables"]["packages"][2];
    assert_eq!(diff["deleted"], 1);
    assert_eq!(diff["inserted"], 1);
    assert_eq!(diff["changed_fields"]["description"], 1);
    let stale = tmp.path().join("stale");
    capture(&c, &u, "other", &stale, false).await?;
    assert!(compare(&c, Before(&a), After(&stale), Desired(&target))
        .await
        .is_err());
    Ok(())
}

#[tokio::test]
async fn reference_rollback_retry_and_orphans() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let p = tmp.path().join("ref");
    exec(&p,"CREATE TABLE ecosystems(code TEXT PRIMARY KEY,enabled INTEGER CHECK(enabled IN(0,1))) STRICT; CREATE TABLE child(e TEXT REFERENCES ecosystems(code));").await?;
    let mut step = json!({"phase":"reference","table":"ecosystems","key":["code"],"rows":[{"code":"cargo","enabled":1},{"code":"npm","enabled":9}]});
    assert!(run(&p, step.clone()).await.is_err());
    step["rows"][1]["enabled"] = json!(1);
    assert_eq!(run(&p, step.clone()).await?, 2);
    assert_eq!(run(&p, step.clone()).await?, 0);
    assert!(apply(&p, &serde_json::from_value(step)?, "wrong")
        .await
        .is_err());
    exec(
        &p,
        "PRAGMA foreign_keys=OFF; INSERT INTO child VALUES('missing')",
    )
    .await?;
    assert!(schema(&url(&p), "main").await.is_err());
    Ok(())
}

#[tokio::test]
async fn product_contracts_reject_corruption() -> Result<()> {
    let cases=[
 (include_str!("state/sonus.json"),"CREATE TABLE user_consents(id TEXT PRIMARY KEY,user_id TEXT,granted INTEGER,consent_version TEXT); INSERT INTO user_consents VALUES('x','u',0,'v1');","UPDATE user_consents SET user_id=NULL"),
 (include_str!("state/quaestor.json"),"CREATE TABLE journal_entry(id TEXT PRIMARY KEY,owner_id TEXT,account_id TEXT,amount_minor INTEGER,direction TEXT); INSERT INTO journal_entry VALUES('x','t','a',9007199254740993,'credit');","UPDATE journal_entry SET amount_minor=-1"),
 (include_str!("state/daedalus.json"),"CREATE TABLE daedalus_client_log_snapshots(id TEXT PRIMARY KEY,dd_user_id TEXT,log_entries_count INTEGER,log_entries_size_bytes INTEGER); INSERT INTO daedalus_client_log_snapshots VALUES('x',NULL,3,90);","UPDATE daedalus_client_log_snapshots SET log_entries_count=-1"),
 (r#"{"product":"ledger","schema":"public","tables":{"postings":{"key":["tenant","seq"],"columns":{"tenant":"text","seq":"integer","amount":"integer","currency":"text"}}},"invariants":[{"rule":"balanced","table":"postings","group":["tenant","currency"],"amount":"amount"}]}"#,"CREATE TABLE postings(tenant TEXT,seq INTEGER,amount INTEGER,currency TEXT,PRIMARY KEY(tenant,seq)); INSERT INTO postings VALUES('t',1,100,'USD'),('t',2,-100,'USD');","UPDATE postings SET currency='EUR' WHERE seq=1")
 ];
    for (spec, ddl, bad) in cases {
        let tmp = tempfile::tempdir()?;
        let p = tmp.path().join("fixture");
        let c = Contract::parse(spec.as_bytes())?;
        exec(&p, ddl).await?;
        capture(&c, &url(&p), "w", &tmp.path().join("start"), true).await?;
        exec(&p, bad).await?;
        assert!(capture(&c, &url(&p), "w", &tmp.path().join("bad"), false)
            .await
            .is_err());
    }
    Ok(())
}

#[tokio::test]
async fn postgres_acl_and_owner_drift() -> Result<()> {
    let Ok(url) = std::env::var("DPM_TEST_DATABASE_URL") else {
        return Ok(());
    };
    let shadow = dpm::source::ShadowDb::create(&url, false).await?;
    let mut db = sqlx::PgConnection::connect(&shadow.url).await?;
    sqlx::raw_sql("CREATE TABLE public.items(id integer PRIMARY KEY)")
        .execute(&mut db)
        .await?;
    let prior = schema(&shadow.url, "public").await?;
    sqlx::raw_sql("GRANT SELECT ON public.items TO PUBLIC")
        .execute(&mut db)
        .await?;
    let grant = schema(&shadow.url, "public").await?;
    sqlx::raw_sql("ALTER TABLE public.items OWNER TO pg_database_owner")
        .execute(&mut db)
        .await?;
    let owner = schema(&shadow.url, "public").await?;
    db.close().await?;
    shadow.drop_db().await;
    assert_ne!(prior["access"], grant["access"]);
    assert_ne!(grant["access"], owner["access"]);
    Ok(())
}
