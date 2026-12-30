//! Hermes Agent state database.
use crate::model::{Read, Session, Source, Tokens};
use jiff::Timestamp;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;

/// Read the session counters, using actual charges when available.
///
/// # Errors
/// Returns an error for inaccessible databases and incompatible schemas.
pub fn read_sessions(path: &Path) -> rusqlite::Result<Read> {
    if matches!(path.try_exists(), Ok(false)) {
        return Ok(Read::default());
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut query = conn.prepare("SELECT CASE WHEN typeof(started_at) IN ('integer','real') THEN CAST(started_at AS INTEGER) END,cwd,model,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,actual_cost_usd FROM sessions")?;
    let rows = query.query_map([], |row| {
        Ok(Session {
            source: Source::Hermes,
            started: Timestamp::from_second(row.get(0)?).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Integer,
                    Box::new(e),
                )
            })?,
            project: row.get(1)?,
            model: row.get(2)?,
            tokens: Tokens {
                input: count(row, 3)?,
                output: count(row, 4)?,
                cache_read: count(row, 5)?,
                cache_write: count(row, 6)?,
            },
            cost_usd: row
                .get::<_, Option<f64>>(7)?
                .filter(|c| c.is_finite() && *c >= 0.0),
        })
    })?;
    let mut read = Read::default();
    for row in rows {
        match row {
            Ok(s) => read.sessions.push(s),
            Err(_) => read.skipped += 1,
        }
    }
    Ok(read)
}

fn count(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(column)?;
    u64::try_from(value).map_err(|_err| rusqlite::Error::IntegralValueOutOfRange(column, value))
}

#[cfg(test)]
mod tests {
    #[test]
    fn invalid_counts_do_not_discard_other_rows() {
        let root = crate::testing::ScratchDir::new("hermes");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("state.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE sessions(started_at,cwd,model,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,actual_cost_usd);
        INSERT INTO sessions VALUES (1712345678.25,NULL,'m',1,2,3,4,0.5),(1712345678,NULL,'m',-1,2,0,0,NULL),(1712345679,NULL,'m',1,0,0,0,-2.0);").unwrap();
        let read = super::read_sessions(&path).unwrap();
        assert_eq!(read.skipped, 1);
        assert_eq!(read.sessions[0].tokens.total(), 10);
        assert_eq!(read.sessions[0].cost_usd, Some(0.5));
        assert_eq!(read.sessions[1].cost_usd, None);
    }
}
