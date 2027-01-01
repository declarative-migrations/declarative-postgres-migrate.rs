use super::*;
use std::cmp::Ordering;
pub struct Before<'a>(pub &'a Path);
pub struct After<'a>(pub &'a Path);
pub struct Desired<'a>(pub &'a Value);

#[derive(Default, Serialize)]
pub struct Changes {
    deleted: u64,
    inserted: u64,
    modified: u64,
    changed_fields: Map<String, u64>,
    // Limit diagnostics independently of table size.
    sample: Vec<(String, Vec<String>)>,
}
#[derive(Default, Serialize)]
struct Summary {
    rows: u64,
    nulls: Map<String, u64>,
    columns: Map<String, String>,
    partitions: Map<String, String>,
}
type Cells = Map<String, Option<String>>;
type Entry = (String, Cells);
impl Summary {
    fn observe(&mut self, k: &str, cells: &Cells) -> Result<()> {
        self.rows += 1;
        let p = &k[..2];
        let prev = self.partitions.entry(p.into()).or_default();
        *prev = digest(&(&*prev, k, cells))?;
        for (col, val) in cells {
            if val.is_none() {
                *self.nulls.entry(col.clone()).or_default() += 1
            }
            let x = self.columns.entry(col.clone()).or_default();
            *x = digest(&(&*x, k, val))?;
        }
        Ok(())
    }
}
#[derive(Serialize)]
pub struct Receipt {
    pub passed: bool,
    contract: String,
    watermark: String,
    version: u8,
    before_header: String,
    after_header: String,
    desired: String,
    pub schema_drift: Vec<String>,
    pub access_drift: bool,
    tables: Map<String, (Summary, Summary, Changes)>,
}
async fn header(db: &mut SqliteConnection, c: &Contract) -> Result<Header> {
    let meta: Vec<String> = sqlx::query_scalar("SELECT header FROM metadata LIMIT 2")
        .fetch_all(&mut *db)
        .await?;
    ensure!(meta.len() == 1, "incomplete evidence");
    let h: Header = serde_json::from_str(&meta[0])?;
    ensure!(
        h.version == 1
            && h.contract == digest(c)?
            && h.keys
                == c.tables
                    .iter()
                    .map(|(n, t)| (n.clone(), t.key.clone()))
                    .collect(),
        "wrong contract or key"
    );
    ensure!(h.rows.keys().eq(c.tables.keys()), "scope mismatch");
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM evidence")
        .fetch_one(db)
        .await?;
    ensure!(
        total >= 0
            && total as u64
                == h.rows
                    .values()
                    .try_fold(0u64, |a, b| a.checked_add(*b))
                    .context("invalid count")?,
        "row count mismatch"
    );
    Ok(h)
}
fn parse(row: Option<sqlx::sqlite::SqliteRow>, t: &Table) -> Result<Option<Entry>> {
    let Some(row) = row else { return Ok(None) };
    let k: String = row.try_get(0)?;
    let v: Cells = serde_json::from_str(row.try_get(1)?)?;
    ensure!(
        k.len() == 64
            && k.bytes().all(|c| c.is_ascii_hexdigit())
            && v.keys().eq(t.columns.keys())
            && v.values()
                .flatten()
                .all(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit())),
        "invalid evidence"
    );
    Ok(Some((k, v)))
}
/// A streaming merge over disk-backed ordered indexes. Partition roots and
/// column roots are computed over the same key order on both engines.
pub async fn compare(
    c: &Contract,
    before: Before<'_>,
    after: After<'_>,
    desired: Desired<'_>,
) -> Result<Receipt> {
    let mut a = open(before.0).await?;
    let mut b = open(after.0).await?;
    let left = header(&mut a, c).await?;
    let right = header(&mut b, c).await?;
    ensure!(left.before && !right.before, "reversed evidence");
    ensure!(
        left.watermark == right.watermark,
        "different comparison boundaries"
    );
    ensure!(
        desired.0["engine"] == right.engine,
        "desired engine mismatch"
    );
    let objects: Map<String, String> = serde_json::from_value(desired.0["objects"].clone())?;
    ensure!(!objects.is_empty(), "missing desired schema");
    let drift: Vec<_> = objects
        .keys()
        .chain(right.catalog.keys())
        .collect::<Set<_>>()
        .into_iter()
        .filter(|k| objects.get(*k) != right.catalog.get(*k))
        .cloned()
        .collect();
    let access_drift = desired.0["access"] != right.access;
    let mut receipt = Receipt {
        version: 1,
        passed: drift.is_empty() && !access_drift,
        contract: digest(c)?,
        watermark: left.watermark.clone(),
        before_header: digest(&left)?,
        after_header: digest(&right)?,
        desired: digest(desired.0)?,
        schema_drift: drift,
        access_drift,
        tables: Map::new(),
    };
    for (name, t) in &c.tables {
        let mut old = Summary::default();
        let mut new = Summary::default();
        let mut changes = Changes::default();
        const ROWS: &str = "SELECT k,v FROM evidence WHERE t=? ORDER BY k";
        let mut ls = sqlx::query(ROWS).bind(name).fetch(&mut a);
        let mut rs = sqlx::query(ROWS).bind(name).fetch(&mut b);
        let mut x = parse(ls.try_next().await?, t)?;
        let mut y = parse(rs.try_next().await?, t)?;
        while x.is_some() || y.is_some() {
            let order = match (&x, &y) {
                (Some((k, _)), Some((j, _))) => k.cmp(j),
                (Some(_), None) => Ordering::Less,
                _ => Ordering::Greater,
            };
            let mut fields = vec![];
            let changed = match (&x, &y, order) {
                (Some((k, one)), Some((_, two)), Ordering::Equal) if one != two => {
                    changes.modified += 1;
                    for (col, val) in one {
                        if two.get(col) != Some(val) {
                            fields.push(col.clone());
                            *changes.changed_fields.entry(col.clone()).or_default() += 1;
                        }
                    }
                    Some(k)
                }
                (Some((k, _)), _, Ordering::Less) => {
                    changes.deleted += 1;
                    Some(k)
                }
                (_, Some((k, _)), Ordering::Greater) => {
                    changes.inserted += 1;
                    Some(k)
                }
                _ => None,
            };
            if let Some(k) = changed {
                receipt.passed = false;
                if changes.sample.len() < 16 {
                    changes.sample.push((k.clone(), fields));
                }
            }
            if order != Ordering::Greater {
                let (k, v) = x.take().context("before cursor")?;
                old.observe(&k, &v)?;
                x = parse(ls.try_next().await?, t)?;
            }
            if order != Ordering::Less {
                let (k, v) = y.take().context("after cursor")?;
                new.observe(&k, &v)?;
                y = parse(rs.try_next().await?, t)?;
            }
        }
        ensure!(
            old.rows == left.rows[name]
                && new.rows == right.rows[name]
                && old.rows >= t.min_rows
                && new.rows >= t.min_rows,
            "incomplete table"
        );
        receipt.tables.insert(name.clone(), (old, new, changes));
    }
    Ok(receipt)
}

/// Independent equality check for accepted receipts. Walk both snapshots in
/// reverse order, directly comparing the complete encoded records. No merge
/// classification, partitioning, cell decoding or digest aggregation is shared.
pub async fn verify_rows(before: Before<'_>, after: After<'_>) -> Result<()> {
    let mut a = open(before.0).await?;
    let mut b = open(after.0).await?;
    const SCAN: &str = "SELECT t,k,v FROM evidence ORDER BY t DESC,k DESC";
    type Record = (String, String, String);
    let mut left = sqlx::query_as::<_, Record>(SCAN).fetch(&mut a);
    let mut right = sqlx::query_as::<_, Record>(SCAN).fetch(&mut b);
    loop {
        let x = left.try_next().await?;
        let y = right.try_next().await?;
        ensure!(x == y, "independent row comparison failed");
        if x.is_none() {
            return Ok(());
        }
    }
}
