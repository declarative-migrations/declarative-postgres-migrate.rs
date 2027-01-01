//! Wrangler removes comments from statements. Treat comments as whitespace,
//! retaining whitespace boundaries, quoted identifiers and literal contents.
//! Deliberately conservative about punctuation, case and expression rewrites.
use super::*;

pub(super) fn fingerprint(sql: &str) -> Result<String> {
    let mut text = String::new();
    let mut gap = false;
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_whitespace() {
            gap = true;
            continue;
        }
        if c == '-' && chars.next_if_eq(&'-').is_some() {
            for x in chars.by_ref() {
                if x == '\n' {
                    break;
                }
            }
            gap = true;
            continue;
        }
        if c == '/' && chars.next_if_eq(&'*').is_some() {
            loop {
                let x = chars.next().context("unterminated SQL comment")?;
                if x == '*' && chars.next_if_eq(&'/').is_some() {
                    break;
                }
            }
            gap = true;
            continue;
        }
        if gap && !text.is_empty() {
            text.push(' ');
        }
        gap = false;
        text.push(c);
        if matches!(c, '\'' | '"' | '`' | '[') {
            let end = if c == '[' { ']' } else { c };
            loop {
                let x = chars.next().context("unterminated SQL quote")?;
                text.push(x);
                if x == end {
                    if end == ']' || chars.next_if_eq(&end).is_none() {
                        break;
                    }
                    text.push(end);
                }
            }
        }
    }
    digest(&text)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wrangler_comments_do_not_change_the_schema() -> Result<()> {
        let ddl = "CREATE TABLE t (\n a TEXT, -- owner's name\n b INTEGER /* units */ NOT NULL)";
        assert_eq!(
            fingerprint(ddl)?,
            fingerprint("CREATE TABLE t (\n a TEXT, \n b INTEGER NOT NULL)")?
        );
        assert_ne!(
            fingerprint(ddl)?,
            fingerprint("CREATE TABLE t ( a TEXT, b INTEGER NULL)")?
        );
        assert_ne!(fingerprint("x /* */ y")?, fingerprint("xy")?);
        Ok(())
    }

    #[test]
    fn quoted_sql_never_loses_comment_or_whitespace_content() -> Result<()> {
        for (x, y) in [
            ("'it''s -- here'", "'it''s -- there'"),
            ("'a  b'", "'a b'"),
            ("\"/*1*/\"", "\"/*2*/\""),
            ("[--one]", "[--two]"),
            ("`a  b`", "`a b`"),
        ] {
            assert_ne!(fingerprint(x)?, fingerprint(y)?);
        }
        assert!(fingerprint("'broken").is_err());
        assert!(fingerprint("/*broken").is_err());
        Ok(())
    }
}
