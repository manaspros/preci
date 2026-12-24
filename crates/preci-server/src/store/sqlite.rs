//! SQLite: one connection behind a mutex, in WAL mode.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Statement};

use super::{
    Failed, Row, Store, TxMark, Val, check_text, check_version, explain, not_in_tx, schema,
};

struct SqliteStore {
    connection: Mutex<Connection>,
}

/// Opens the database file, creating it and its folder if needed.
pub fn open_sqlite(path: &Path) -> Result<Arc<dyn Store>> {
    let what = || format!("could not open the database {}", path.display());
    if let Some(folder) = path.parent() {
        create_private_folder(folder).with_context(what)?;
    }
    create_private_file(path).with_context(what)?;
    let connection = Connection::open(path).with_context(what)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .with_context(what)?;
    connection.pragma_update(None, "foreign_keys", true)?;
    let store = SqliteStore {
        connection: Mutex::new(connection),
    };
    store
        .transaction(&mut |tx| {
            check_version(tx)?;
            tx.with(|connection| {
                Ok(connection.execute_batch(&schema("INTEGER PRIMARY KEY AUTOINCREMENT"))?)
            })
        })
        .map_err(|error| {
            explain(error, || {
                format!("could not set up the database {}", path.display())
            })
        })?;
    Ok(Arc::new(store))
}

/// The database holds secrets such as the App key, so only this user may read it.
/// SQLite gives its `-wal` and `-shm` files the same mode.
#[cfg(unix)]
fn create_private_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn create_private_file(path: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map(drop)
}

#[cfg(unix)]
fn create_private_folder(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

#[cfg(not(unix))]
fn create_private_folder(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

impl SqliteStore {
    fn lock(&self) -> MutexGuard<'_, Connection> {
        let connection = self
            .connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // A caller that panicked inside a transaction left it open.
        if !connection.is_autocommit() {
            let _ = connection.execute_batch("ROLLBACK");
        }
        connection
    }

    fn transaction(&self, f: &mut dyn FnMut(&SqliteTx<'_>) -> Result<()>) -> Result<()> {
        let _mark = TxMark::set()?;
        let mut connection = self.lock();
        connection.execute_batch("BEGIN IMMEDIATE")?;
        let tx = SqliteTx {
            connection: Mutex::new(&mut connection),
            failed: Failed::default(),
        };
        let result = f(&tx).and_then(|()| tx.failed.check());
        let result = result.and_then(|()| Ok(connection.execute_batch("COMMIT")?));
        if result.is_err() && !connection.is_autocommit() {
            connection.execute_batch("ROLLBACK")?;
        }
        result
    }
}

impl Store for SqliteStore {
    fn exec(&self, sql: &str, args: &[Val]) -> Result<u64> {
        not_in_tx()?;
        exec(&self.lock(), sql, args)
    }

    fn query(&self, sql: &str, args: &[Val]) -> Result<Vec<Row>> {
        not_in_tx()?;
        query(&self.lock(), sql, args)
    }

    fn tx(&self, f: &mut dyn FnMut(&dyn Store) -> Result<()>) -> Result<()> {
        self.transaction(&mut |tx| f(tx))
    }
}

struct SqliteTx<'a> {
    /// A mutex only because `Store` is `Sync` and a connection isn't.
    connection: Mutex<&'a mut Connection>,
    failed: Failed,
}

impl SqliteTx<'_> {
    fn with<T>(&self, run: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let connection = self
            .connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.failed.note(run(&connection))
    }
}

impl Store for SqliteTx<'_> {
    fn exec(&self, sql: &str, args: &[Val]) -> Result<u64> {
        self.with(|connection| exec(connection, sql, args))
    }

    fn query(&self, sql: &str, args: &[Val]) -> Result<Vec<Row>> {
        self.with(|connection| query(connection, sql, args))
    }

    fn tx(&self, _: &mut dyn FnMut(&dyn Store) -> Result<()>) -> Result<()> {
        bail!("a transaction can't start inside another one")
    }
}

/// SQLite treats `$1` as a name and numbers names by where they appear, so bind by name.
fn bind(statement: &mut Statement<'_>, args: &[Val]) -> Result<()> {
    check_text(args)?;
    if statement.parameter_count() != args.len() {
        bail!(
            "the statement has {} parameters, but got {}",
            statement.parameter_count(),
            args.len()
        );
    }
    for (number, value) in (1..).zip(args) {
        let index = statement
            .parameter_index(&format!("${number}"))?
            .with_context(|| format!("the statement has no parameter ${number}"))?;
        match value {
            Val::Null => statement.raw_bind_parameter(index, rusqlite::types::Null)?,
            Val::Int(value) => statement.raw_bind_parameter(index, value)?,
            Val::Text(value) => statement.raw_bind_parameter(index, value)?,
        }
    }
    Ok(())
}

fn exec(connection: &Connection, sql: &str, args: &[Val]) -> Result<u64> {
    let mut statement = connection.prepare_cached(sql)?;
    bind(&mut statement, args)?;
    Ok(statement.raw_execute()? as u64)
}

fn query(connection: &Connection, sql: &str, args: &[Val]) -> Result<Vec<Row>> {
    let mut statement = connection.prepare_cached(sql)?;
    bind(&mut statement, args)?;
    let columns: Arc<[String]> = statement.column_names().map(str::to_string).collect();
    let mut rows = statement.raw_query();
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let values = (0..columns.len())
            .map(|index| match row.get_ref(index)? {
                ValueRef::Null => Ok(Val::Null),
                ValueRef::Integer(value) => Ok(Val::Int(value)),
                ValueRef::Text(value) => Ok(Val::Text(std::str::from_utf8(value)?.to_string())),
                other => bail!(
                    "column `{}` has type {}, which the store doesn't use",
                    columns[index],
                    other.data_type()
                ),
            })
            .collect::<Result<_>>()?;
        result.push(Row {
            columns: columns.clone(),
            values,
        });
    }
    Ok(result)
}
