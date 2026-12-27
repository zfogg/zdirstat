use gotel::{Query, SqlTracer, process, sequel::Dialect};
use rusqlite::{Connection, OptionalExtension, Row, Statement, ToSql};
use std::{ops::ControlFlow, sync::OnceLock};

use crate::telemetry::{self, Context};

static TRACER: OnceLock<SqlTracer> = OnceLock::new();

/// Suppresses per-query SQL spans on the current thread for bulk loops
/// (e.g. scan/MFT staging and index commits) while keeping outer operation spans.
pub(super) fn without_tracing<T>(run: impl FnOnce() -> T) -> T {
    telemetry::without_tracing(run)
}

fn traced<T, E>(
    name: &'static str,
    sql: &'static str,
    run: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    if telemetry::tracing_suppressed() {
        return run();
    }
    if let Some(app) = process::application() {
        if TRACER.get().is_none()
            && let Ok(tracer) = app.application_database(Dialect::Sqlite, "index")
        {
            let _ = TRACER.set(tracer);
        }
        if let Some(tracer) = TRACER.get() {
            let mut query = Query::new(name, sql);
            query.analysis.omit_query_text = true;
            return tracer.query(&Context::current(), query, run);
        }
    }
    run()
}

fn with_statement<T, E: From<rusqlite::Error>>(
    connection: &Connection,
    name: &'static str,
    sql: &'static str,
    run: impl FnOnce(&mut Statement<'_>) -> Result<T, E>,
) -> Result<T, E> {
    traced(name, sql, || {
        let mut statement = connection.prepare_cached(sql)?;
        run(&mut statement)
    })
}

pub(super) fn batch(
    connection: &Connection,
    name: &'static str,
    sql: &'static str,
) -> rusqlite::Result<()> {
    if telemetry::tracing_suppressed() {
        return connection.execute_batch(sql);
    }
    if let Some(traced) = crate::telemetry::sqlite(connection) {
        traced.execute_batch(&Context::current(), name, sql)
    } else {
        connection.execute_batch(sql)
    }
}

pub(super) fn sqlite_row<T>(
    connection: &Connection,
    name: &'static str,
    sql: &'static str,
    decode: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    with_statement(connection, name, sql, |statement| {
        statement.query_row([], decode)
    })
}

pub(super) trait TypedQuery {
    const NAME: &'static str;
    const SQL: &'static str;

    fn params(&self) -> impl AsRef<[(&str, &dyn ToSql)]>;

    fn run<T, E: From<rusqlite::Error>>(
        &self,
        connection: &Connection,
        run: impl FnOnce(&mut Statement<'_>, &[(&str, &dyn ToSql)]) -> Result<T, E>,
    ) -> Result<T, E> {
        with_statement(connection, Self::NAME, Self::SQL, |statement| {
            let params = self.params();
            run(statement, params.as_ref())
        })
    }
}

pub(super) trait ReadQuery: TypedQuery {
    type Row;
    const DECODE: fn(&Row<'_>) -> rusqlite::Result<Self::Row>;

    fn one(&self, connection: &Connection) -> rusqlite::Result<Self::Row> {
        self.run(connection, |statement, params| {
            statement.query_row(params, Self::DECODE)
        })
    }

    fn optional(&self, connection: &Connection) -> rusqlite::Result<Option<Self::Row>> {
        self.run(connection, |statement, params| {
            statement.query_row(params, Self::DECODE).optional()
        })
    }

    fn map<T, E: From<rusqlite::Error>>(
        &self,
        connection: &Connection,
        mut decode: impl FnMut(Self::Row) -> Result<T, E>,
    ) -> Result<Vec<T>, E> {
        self.run(connection, |statement, params| {
            statement
                .query_map(params, Self::DECODE)?
                .map(|row| decode(row?))
                .collect()
        })
    }

    // Supply a SQL limit of limit + 1. The extra row is evidence of overflow.
    fn map_bounded<T>(
        &self,
        connection: &Connection,
        limit: u32,
        mut decode: impl FnMut(Self::Row) -> Result<T, super::Error>,
    ) -> Result<Vec<T>, super::Error> {
        use super::storage::MAX_MATERIALIZED_BYTES;
        use rusqlite::types::ValueRef;

        self.run(connection, |statement, params| {
            let columns = statement.column_count();
            let mut rows = statement.query(params)?;
            let mut result = Vec::new();
            let mut bytes = 0usize;
            while let Some(row) = rows.next()? {
                if result.len() == limit as usize {
                    return Err(super::Error::limit(Self::NAME, limit, "rows"));
                }
                for column in 0..columns {
                    if let ValueRef::Blob(value) | ValueRef::Text(value) = row.get_ref(column)? {
                        bytes += value.len();
                        if bytes > MAX_MATERIALIZED_BYTES as usize {
                            return Err(super::Error::limit(
                                Self::NAME,
                                MAX_MATERIALIZED_BYTES,
                                "SQL text and blob bytes",
                            ));
                        }
                    }
                }
                result.push(decode(Self::DECODE(row)?)?);
            }
            Ok(result)
        })
    }

    fn visit<E: From<super::Error>>(
        &self,
        connection: &Connection,
        mut visit: impl FnMut(Self::Row) -> Result<ControlFlow<()>, E>,
    ) -> Result<(), E> {
        let outcome = self.run(connection, |statement, params| -> rusqlite::Result<_> {
            let mut rows = statement.query(params)?;
            while let Some(row) = rows.next()? {
                match visit(Self::DECODE(row)?) {
                    Ok(ControlFlow::Continue(())) => {}
                    Ok(ControlFlow::Break(())) => break,
                    Err(error) => return Ok(Err(error)),
                }
            }
            Ok(Ok(()))
        });
        outcome.map_err(super::Error::from)?
    }
}

pub(super) trait WriteQuery: TypedQuery {
    fn execute(&self, connection: &Connection) -> rusqlite::Result<usize> {
        self.run(connection, |statement, params| statement.execute(params))
    }
}
