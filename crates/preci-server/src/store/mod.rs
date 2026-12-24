//! The database: one small interface over SQLite and Postgres.
//!
//! Both run the same SQL text. To keep a statement valid on both:
//! - number the parameters (`$1`, `$2`, …); they bind by number and may repeat
//! - use `ON CONFLICT DO NOTHING` and `RETURNING`; both databases have them
//! - write `CAST(SUM(x) AS BIGINT)`, because Postgres sums into a type we don't decode
//! - store booleans as 0 or 1 and times as Unix seconds
//! - a parameter for a BIGINT column must be an integer; Postgres refuses text there

mod lock;
mod postgres;
mod sqlite;
mod tls;

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow, bail};

pub use lock::{ServerLock, WAIT, lock_postgres, lock_sqlite};
pub use postgres::open_postgres;
pub use sqlite::open_sqlite;
pub use tls::crypto_provider;

use crate::settings::Advised;

/// Raised when `schema.sql` changes in a way an older server can't work with.
const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = include_str!("schema.sql");

/// The database. Calls block, so HTTP handlers make them inside [`crate::http::blocking`].
pub trait Store: Send + Sync {
    /// Runs a statement and returns how many rows it changed.
    fn exec(&self, sql: &str, args: &[Val]) -> Result<u64>;

    /// Runs a statement and returns its rows.
    fn query(&self, sql: &str, args: &[Val]) -> Result<Vec<Row>>;

    /// Runs `f` in one transaction. It is kept only when `f` returns `Ok` and every statement in it
    /// worked, even if `f` ignored a statement's error.
    ///
    /// Inside `f`, use only the store it receives. Calling the outer one is an error.
    fn tx(&self, f: &mut dyn FnMut(&dyn Store) -> Result<()>) -> Result<()>;
}

/// A value going into or coming out of the database.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Val {
    Null,
    Int(i64),
    Text(String),
}

impl From<i64> for Val {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<i32> for Val {
    fn from(value: i32) -> Self {
        Self::Int(value.into())
    }
}

impl From<u32> for Val {
    fn from(value: u32) -> Self {
        Self::Int(value.into())
    }
}

impl From<bool> for Val {
    fn from(value: bool) -> Self {
        Self::Int(value.into())
    }
}

impl From<&str> for Val {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<String> for Val {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&String> for Val {
    fn from(value: &String) -> Self {
        Self::Text(value.clone())
    }
}

impl<T: Into<Val>> From<Option<T>> for Val {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Into::into)
    }
}

/// `vals![repo, 5, Val::Null]`: the parameters of a statement.
#[macro_export]
macro_rules! vals {
    ($($value:expr),* $(,)?) => {
        [$($crate::store::Val::from($value)),*]
    };
}

/// Text with a NUL character. Postgres can't store it, so SQLite doesn't get it either.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("text with a NUL character can't be stored")]
pub struct HasNul;

/// Says what failed, unless the error already tells people everything.
fn explain(error: anyhow::Error, what: impl FnOnce() -> String) -> anyhow::Error {
    if error.is::<Advised>() {
        return error;
    }
    error.context(what())
}

fn check_text(args: &[Val]) -> Result<(), HasNul> {
    let has_nul = |arg: &Val| matches!(arg, Val::Text(text) if text.contains('\0'));
    if args.iter().any(has_nul) {
        return Err(HasNul);
    }
    Ok(())
}

/// One result row. Columns are read by name.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Row {
    columns: Arc<[String]>,
    values: Vec<Val>,
}

impl Row {
    fn get(&self, column: &str) -> Result<&Val> {
        self.columns
            .iter()
            .position(|name| name == column)
            .map(|index| &self.values[index])
            .with_context(|| format!("the result has no column `{column}`"))
    }

    pub fn opt_int(&self, column: &str) -> Result<Option<i64>> {
        match self.get(column)? {
            Val::Null => Ok(None),
            Val::Int(value) => Ok(Some(*value)),
            Val::Text(_) => bail!("column `{column}` is text, not a number"),
        }
    }

    pub fn opt_text(&self, column: &str) -> Result<Option<&str>> {
        match self.get(column)? {
            Val::Null => Ok(None),
            Val::Text(value) => Ok(Some(value)),
            Val::Int(_) => bail!("column `{column}` is a number, not text"),
        }
    }

    pub fn int(&self, column: &str) -> Result<i64> {
        self.opt_int(column)?
            .with_context(|| format!("column `{column}` is null"))
    }

    pub fn text(&self, column: &str) -> Result<&str> {
        self.opt_text(column)?
            .with_context(|| format!("column `{column}` is null"))
    }
}

/// `schema.sql` for one database.
fn schema(id_column: &str) -> String {
    SCHEMA.replace("{{id}}", id_column)
}

/// Records the schema version, or refuses a database that a newer server has changed. Runs before
/// the schema, in the same transaction: the schema would bring back what the newer one removed.
fn check_version(store: &dyn Store) -> Result<()> {
    // The one table every version has.
    store.exec(
        "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
        &[],
    )?;
    store.exec(
        "INSERT INTO settings (key, value) VALUES ('schema_version', $1) ON CONFLICT DO NOTHING",
        &[Val::Text(SCHEMA_VERSION.to_string())],
    )?;
    let rows = store.query(
        "SELECT value FROM settings WHERE key = 'schema_version'",
        &[],
    )?;
    let found: i64 = rows
        .first()
        .context("the schema version is missing")?
        .text("value")?
        .parse()
        .context("the schema version isn't a number")?;
    if found > SCHEMA_VERSION {
        return Err(Advised(format!(
            "This database was written by a newer preci-server (schema {found}, this server knows {SCHEMA_VERSION}). Run the newer version."
        ))
        .into());
    }
    Ok(())
}

thread_local! {
    static IN_TX: Cell<bool> = const { Cell::new(false) };
}

/// Marks this thread as inside a transaction until dropped.
struct TxMark;

impl TxMark {
    fn set() -> Result<Self> {
        not_in_tx()?;
        IN_TX.set(true);
        Ok(Self)
    }
}

impl Drop for TxMark {
    fn drop(&mut self) {
        IN_TX.set(false);
    }
}

/// On SQLite the outer store would wait for itself; on Postgres it would silently use another
/// connection. Both get the same error instead.
fn not_in_tx() -> Result<()> {
    if IN_TX.get() {
        bail!("inside a transaction, use the store passed to it");
    }
    Ok(())
}

/// Remembers that a statement failed, for transactions whose caller ignored the error.
#[derive(Default)]
struct Failed(AtomicBool);

impl Failed {
    fn note<T>(&self, result: Result<T>) -> Result<T> {
        if result.is_err() {
            self.0.store(true, Ordering::Relaxed);
        }
        result
    }

    fn check(&self) -> Result<()> {
        if self.0.load(Ordering::Relaxed) {
            return Err(anyhow!(
                "a statement in the transaction failed, so nothing was saved"
            ));
        }
        Ok(())
    }
}
