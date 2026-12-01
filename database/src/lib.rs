//! `novelnote_database` provides the SQLite [`Database`] interface for NovelNote, a self-hosted
//! book tracker.

pub mod sessions;
pub mod users;

use std::{
    any::Any,
    error::Error,
    path::Path,
    str::FromStr,
    sync::Arc,
    thread::{self, JoinHandle},
};

use itertools::Itertools;
use rusqlite::{
    CachedStatement, OptionalExtension, Params, Row, Statement, Transaction,
    types::{FromSql, Type},
};
use rusqlite_migration::{M, Migrations};
use thiserror::Error;
use tokio::{
    sync::{
        mpsc,
        oneshot::{self, error::TryRecvError},
    },
    task::spawn_blocking,
};
use tracing::{debug, instrument, trace, trace_span};
use tracing_error::SpanTrace;
use uuid::Uuid;

pub use crate::{sessions::Sessions, users::Users};

/// Slice of database schema migrations.
const MIGRATIONS_SLICE: &[M] = &[
    M::up(include_str!("migrations/users.sql"))
        .down("DROP TRIGGER user_email_verified; DROP TABLE users;"),
    M::up(include_str!("migrations/sessions.sql"))
        .down("DROP VIEW valid_sessions; DROP TABLE sessions;"),
];

/// Database schema migrations.
const MIGRATIONS: Migrations = Migrations::from_slice(MIGRATIONS_SLICE);

/// Handle to NovelNote's database connection.
///
/// Uses [`Arc`]s internally so it is cheap to clone.
#[derive(Debug, Clone)]
pub struct Database {
    /// Channel for sending functions to call with the [`rusqlite::Connection`].
    sender: mpsc::Sender<CallFn>,

    /// Handle for gracefully closing the database connection.
    close_handle: Arc<CloseHandle>,
}

/// Boxed function for sending to the thread created in [`Connection::spawn()`].
type CallFn = Box<dyn FnOnce(&mut rusqlite::Connection) + Send>;

impl Database {
    /// Open a SQLite database at the given `path`.
    ///
    /// The database is opened in WAL mode.
    ///
    /// The connection to the database is spawned on a new thread. The returned handle can be used
    /// to communicate via a channel. `buffer` determines how many messages that channel will accept
    /// before exerting backpressure. 100 is a good default for `buffer`.
    ///
    /// # Errors
    ///
    /// Returns an error if there was a problem opening the database or initializing it.
    #[instrument(level = "debug", fields(path = %path.as_ref().display()))]
    pub async fn open<P>(path: P, buffer: usize) -> Result<Self, OpenError>
    where
        P: AsRef<Path> + Send + 'static,
    {
        let connection = Connection::open(path).await?;
        trace!("database connection open");

        let (sender, close_handle) = connection.spawn(buffer);

        Ok(Self {
            sender,
            close_handle: Arc::new(close_handle),
        })
    }

    /// Open a SQLite database in memory.
    ///
    /// The connection to the database is spawned on a new thread. The returned handle can be used
    /// to communicate via a channel. `buffer` determines how many messages that channel will accept
    /// before exerting backpressure. 100 is a good default for `buffer`.
    ///
    /// # Errors
    ///
    /// Returns an error if there was a problem opening the database or initializing it.
    #[instrument(level = "debug")]
    pub async fn open_in_memory(buffer: usize) -> Result<Self, OpenError> {
        let connection = Connection::open_in_memory().await?;
        trace!("database connection open");

        let (sender, close_handle) = connection.spawn(buffer);

        Ok(Self {
            sender,
            close_handle: Arc::new(close_handle),
        })
    }

    /// Check if the channel to the connection thread is open.
    #[must_use]
    #[inline]
    pub fn is_open(&self) -> bool {
        !self.sender.is_closed()
    }

    /// Backup the database to a new SQLite database file.
    ///
    /// The backup uses the [`VACUUM INTO`](https://sqlite.org/lang_vacuum.html#vacuuminto) command.
    /// It may take more time than a simple file copy, but the backup will be smaller.
    ///
    /// # Errors
    ///
    /// Returns an error if the database is closed or the backup fails.
    //
    // Takes a string for the path because it is used as a SQL parameter.
    #[instrument(level = "trace", skip(self))]
    pub async fn backup(&self, path: String) -> Result<(), ExecuteError> {
        self.execute("VACUUM INTO ?1", path).await.map(|_| ())
    }

    /// Interact with the `users` table.
    #[must_use]
    pub const fn users(&self) -> Users<'_> {
        Users { database: self }
    }

    /// Interact with the `sessions` table.
    #[must_use]
    pub const fn sessions(&self) -> Sessions<'_> {
        Sessions { database: self }
    }

    /// Execute a single SQL statement.
    ///
    /// Returns the number of rows changed, inserted, or deleted.
    ///
    /// # Errors
    ///
    /// Returns an error if the database is closed or SQLite returned an error.
    async fn execute<P>(&self, sql: &'static str, params: P) -> Result<usize, ExecuteError>
    where
        P: AsParams + Send + 'static,
    {
        self.call(move |connection| connection.execute(sql, params.as_params()))
            .await?
            .map_err(ExecuteError::from_rusqlite)
    }

    /// Execute a SQL query that returns multiple rows.
    ///
    /// # Errors
    ///
    /// Returns an error if the database is closed or SQLite returned an error.
    async fn query<P, F, T>(
        &self,
        sql: &'static str,
        params: P,
        map_fn: F,
    ) -> Result<Vec<T>, ExecuteError>
    where
        P: AsParams + Send + 'static,
        F: FnMut(&Row<'_>) -> Result<T, rusqlite::Error> + Send + 'static,
        T: Send + 'static,
    {
        self.call(move |connection| connection.query(sql, params, map_fn))
            .await?
            .map_err(ExecuteError::from_rusqlite)
    }

    /// Execute a SQL query that may return a single row.
    ///
    /// # Errors
    ///
    /// Returns an error if the database is closed, SQLite returned an error, or more than one row
    /// was returned.
    async fn query_optional<P, F, T>(
        &self,
        sql: &'static str,
        params: P,
        map_fn: F,
    ) -> Result<Option<T>, ExecuteError>
    where
        P: AsParams + Send + 'static,
        F: FnOnce(&Row<'_>) -> Result<T, rusqlite::Error> + Send + 'static,
        T: Send + 'static,
    {
        self.call(move |connection| connection.query_optional(sql, params, map_fn))
            .await?
            .map_err(ExecuteError::from_rusqlite)
    }

    /// Execute a cached SQL query that may return a single row.
    ///
    /// # Errors
    ///
    /// Returns an error if the database is closed, SQLite returned an error, or more than one row
    /// was returned.
    async fn query_optional_cached<P, F, T>(
        &self,
        sql: &'static str,
        params: P,
        map_fn: F,
    ) -> Result<Option<T>, ExecuteError>
    where
        P: AsParams + Send + 'static,
        F: FnOnce(&Row<'_>) -> Result<T, rusqlite::Error> + Send + 'static,
        T: Send + 'static,
    {
        self.call(move |connection| connection.query_optional_cached(sql, params, map_fn))
            .await?
            .map_err(ExecuteError::from_rusqlite)
    }

    /// Execute a database transaction.
    ///
    /// The transaction is committed if the given function is successful.
    ///
    /// # Errors
    ///
    /// Returns an error if the database is closed, the transaction failed, or SQLite returned an
    /// error.
    async fn transaction<F, T>(&self, f: F) -> Result<T, ExecuteError>
    where
        F: FnOnce(&mut Transaction) -> Result<T, rusqlite::Error> + Send + 'static,
        T: Send + 'static,
    {
        self.call(|connection| {
            let mut transaction = connection.transaction()?;
            let result = f(&mut transaction)?;
            transaction.commit()?;
            Ok(result)
        })
        .await?
        .map_err(ExecuteError::from_rusqlite)
    }

    /// Pass a function to call on the connection's thread.
    ///
    /// # Errors
    ///
    /// Returns an error if connection has been closed.
    async fn call<T, F>(&self, f: F) -> Result<T, ConnectionClosed>
    where
        T: Send + 'static,
        F: FnOnce(&mut rusqlite::Connection) -> T + Send + 'static,
    {
        let (sender, receiver) = oneshot::channel();
        // Channel capacity reserved before sending to avoid Box allocation when channel is full.
        self.sender.reserve().await?.send(Box::new(|connection| {
            #[expect(
                let_underscore_drop,
                clippy::let_underscore_must_use,
                reason = "receiver is never dropped"
            )]
            let _ = sender.send(f(connection));
        }));

        receiver.await.map_err(Into::into)
    }

    /// Close the database connection.
    ///
    /// # Errors
    ///
    /// Returns an error if another database connection handle still exists, there was a database
    /// error, or the connection thread panicked.
    #[instrument(level = "debug", skip(self))]
    pub async fn close(self) -> Result<(), CloseError> {
        drop(self.sender);
        let close_handle = Arc::into_inner(self.close_handle).ok_or(CloseError::OpenConnection)?;
        debug!("closing database connection");
        close_handle.close_and_join().await
    }
}

/// Error returned when [opening](Database::open()) a [`Database`] fails.
#[derive(Error, Debug)]
pub enum OpenError {
    /// Error opening the database for writing.
    #[error("error opening the database")]
    Open(#[from] DatabaseError),

    /// Error initializing the database.
    #[error("error initializing the database")]
    Init(#[from] InitError),

    /// The thread opening and initializing the database panicked.
    #[error(
        "panic while opening or initializing the database{}",
        .message
            .as_ref()
            .map_or_else(String::new, |message| format!(" with message \"{message}\""))
    )]
    Panic {
        /// Message the thread panicked with.
        message: Option<String>,

        /// Tracing context.
        context: SpanTrace,
    },
}

impl OpenError {
    /// Create a [`OpenError::Panic`], capturing the current span trace.
    fn from_panic(payload: Box<dyn Any + Send>) -> Self {
        Self::Panic {
            message: panic_payload_into_string(payload),
            context: SpanTrace::capture(),
        }
    }
}

/// SQLite error.
#[derive(Error, Debug)]
#[error("SQLite error")]
pub struct DatabaseError {
    /// Source of the error.
    source: rusqlite::Error,

    /// Tracing context.
    context: SpanTrace,
}

impl DatabaseError {
    /// Create a new [`DatabaseError`], capturing the current span trace.
    fn new(source: rusqlite::Error) -> Self {
        Self {
            source,
            context: SpanTrace::capture(),
        }
    }
}

/// Error returned when initializing the database fails.
#[derive(Error, Debug)]
pub enum InitError {
    /// Error setting PRAGMA options.
    #[error("error setting pragma options")]
    Pragma(#[from] DatabaseError),

    /// Error running database schema migrations.
    #[error("error running schema migrations")]
    Migrations(#[from] MigrationsError),
}

/// Error returned when running the database schema migrations fails.
#[derive(Error, Debug)]
#[error("SQLite migrations error")]
pub struct MigrationsError {
    /// Source of the error.
    source: Box<rusqlite_migration::Error>,

    /// Tracing context.
    context: SpanTrace,
}

impl MigrationsError {
    /// Create a new [`MigrationsError`], capturing the current span trace.
    fn new(source: rusqlite_migration::Error) -> Self {
        Self {
            source: Box::new(source),
            context: SpanTrace::capture(),
        }
    }
}

/// Error returned when executing a command on the [`Database`] connection.
#[derive(Error, Debug)]
pub enum ExecuteError {
    /// SQLite returned an error when executing the command.
    #[error("SQLite error")]
    Database(#[from] DatabaseError),

    /// Database connection is closed.
    #[error("database connection is closed")]
    Closed,
}

impl From<ConnectionClosed> for ExecuteError {
    fn from(_: ConnectionClosed) -> Self {
        Self::Closed
    }
}

impl ExecuteError {
    /// Create [`ExecuteError::Database`] from a [`rusqlite::Error`].
    fn from_rusqlite(source: rusqlite::Error) -> Self {
        DatabaseError::new(source).into()
    }
}

/// Error returned when attempting to send a message to the connection thread but the channel is
/// already closed.
#[derive(Error, Debug, Clone, Copy, PartialEq, Eq)]
#[error("connection to the database is closed")]
struct ConnectionClosed;

impl<T> From<mpsc::error::SendError<T>> for ConnectionClosed {
    fn from(_: mpsc::error::SendError<T>) -> Self {
        Self
    }
}

impl From<oneshot::error::RecvError> for ConnectionClosed {
    fn from(_: oneshot::error::RecvError) -> Self {
        Self
    }
}

/// Error returned when inserting a new row into a database table fails.
#[derive(Error, Debug)]
pub enum InsertError<D> {
    /// New row had a duplicate value for a column or columns that must have unique values.
    #[error("new row must have a unique `{0}`")]
    Duplicate(D),

    /// Error executing database command.
    #[error("error executing database command")]
    Execute(#[from] ExecuteError),
}

/// Extension trait for [`rusqlite::Connection`].
trait RusqliteConnectionExt {
    /// Prepare a SQL statement for executing.
    ///
    /// # Errors
    ///
    /// Returns an error if SQLite does.
    fn prepare(&self, sql: &str) -> Result<Statement<'_>, rusqlite::Error>;

    /// Prepare a cached SQL statement for executing.
    ///
    /// # Errors
    ///
    /// Returns an error if SQLite does.
    fn prepare_cached(&self, sql: &str) -> Result<CachedStatement<'_>, rusqlite::Error>;

    /// Execute a cached SQL statement.
    ///
    /// Returns the number of rows changed, inserted, or deleted.
    ///
    /// # Errors
    ///
    /// Returns an error if binding the parameters fails, the executed statement returns rows, or SQLite
    /// returns an error.
    fn execute_cached(&self, sql: &str, params: impl AsParams) -> Result<usize, rusqlite::Error> {
        self.prepare_cached(sql)?.execute(params.as_params())
    }

    /// Execute a SQL query that returns multiple rows.
    ///
    /// # Errors
    ///
    /// Returns an error if binding the parameters fails or SQLite returned an error.
    fn query<T>(
        &self,
        sql: &str,
        params: impl AsParams,
        map_fn: impl FnMut(&Row<'_>) -> Result<T, rusqlite::Error>,
    ) -> Result<Vec<T>, rusqlite::Error> {
        self.prepare(sql)?
            .query_map(params.as_params(), map_fn)?
            .try_collect()
    }

    /// Execute a SQL query that returns a single row with a single value.
    ///
    /// # Errors
    ///
    /// Returns an error if binding the parameters fails, SQLite returned an error, more than one
    /// row was returned, or no rows were returned.
    fn query_value<T: FromSql>(
        &self,
        sql: &str,
        params: impl AsParams,
    ) -> Result<T, rusqlite::Error> {
        self.prepare(sql)?
            .query_one(params.as_params(), |row| row.get(0))
    }

    /// Execute a SQL query that may return a single row.
    ///
    /// # Errors
    ///
    /// Returns an error if binding the parameters fails, SQLite returned an error, or more than one
    /// row was returned.
    fn query_optional<T>(
        &self,
        sql: &str,
        params: impl AsParams,
        map_fn: impl FnOnce(&Row<'_>) -> Result<T, rusqlite::Error>,
    ) -> Result<Option<T>, rusqlite::Error> {
        self.prepare(sql)?
            .query_one(params.as_params(), map_fn)
            .optional()
    }

    /// Execute a cached SQL query that may return a single row.
    ///
    /// # Errors
    ///
    /// Returns an error if binding the parameters fails, SQLite returned an error, or more than one
    /// row was returned.
    fn query_optional_cached<T>(
        &self,
        sql: &str,
        params: impl AsParams,
        map_fn: impl FnOnce(&Row<'_>) -> Result<T, rusqlite::Error>,
    ) -> Result<Option<T>, rusqlite::Error> {
        self.prepare_cached(sql)?
            .query_one(params.as_params(), map_fn)
            .optional()
    }
}

impl RusqliteConnectionExt for rusqlite::Connection {
    fn prepare(&self, sql: &str) -> Result<Statement<'_>, rusqlite::Error> {
        Self::prepare(self, sql)
    }

    fn prepare_cached(&self, sql: &str) -> Result<CachedStatement<'_>, rusqlite::Error> {
        Self::prepare_cached(self, sql)
    }
}

/// Convert a type into parameters for a SQL statement.
trait AsParams {
    /// Convert this value into SQL statement/query parameters.
    fn as_params(&self) -> impl Params;
}

impl<T: AsParams> AsParams for &T {
    fn as_params(&self) -> impl Params {
        T::as_params(self)
    }
}

impl AsParams for () {
    fn as_params(&self) -> impl Params {}
}

impl AsParams for String {
    fn as_params(&self) -> impl Params {
        [self]
    }
}

impl AsParams for Uuid {
    fn as_params(&self) -> impl Params {
        [*self]
    }
}

/// Error returned when [closing](Database::close()) the [`Database`] connection fails.
#[derive(Error, Debug)]
pub enum CloseError {
    /// At least one other connection handle to the database still exists.
    #[error("other connection handles still exist")]
    OpenConnection,

    /// The database returned an error while closing.
    #[error("database error while closing")]
    Database(#[from] DatabaseError),

    /// The connection thread panicked before closing.
    #[error(
        "the connection thread panicked{}",
        .message
            .as_ref()
            .map_or_else(String::new, |message| format!(" with message \"{message}\""))
    )]
    Panic {
        /// Message the thread panicked with.
        message: Option<String>,

        /// Tracing context.
        context: SpanTrace,
    },
}

impl CloseError {
    /// Create a [`CloseError::Panic`], capturing the current span trace.
    fn from_panic(payload: Box<dyn Any + Send + 'static>) -> Self {
        Self::Panic {
            message: panic_payload_into_string(payload),
            context: SpanTrace::capture(),
        }
    }
}

/// Convert a payload from a caught panic into a string if that was the payload, which it usually
/// is.
fn panic_payload_into_string(payload: Box<dyn Any + Send>) -> Option<String> {
    payload.downcast().map_or_else(
        |payload| {
            payload
                .downcast::<&'static str>()
                .ok()
                .map(|string| (*string).to_owned())
        },
        |string| Some(*string),
    )
}

/// Connection to the SQLite database.
///
/// Wrapper around a [`rusqlite::Connection`] which is [spawned](Self::spawn()) onto another thread
/// and handles incoming task requests until the channel is closed.
#[derive(Debug)]
struct Connection(rusqlite::Connection);

impl Connection {
    /// Open a SQLite database at the given `path`.
    ///
    /// # Errors
    ///
    /// Returns an error if there was a problem opening the database or initializing it.
    async fn open(path: impl AsRef<Path> + Send + 'static) -> Result<Self, OpenError> {
        let connection = spawn_blocking(|| {
            let mut connection = rusqlite::Connection::open(path).map_err(DatabaseError::new)?;
            init_db(&mut connection)?;
            Ok(connection)
        })
        .await
        .map_err(|error| OpenError::from_panic(error.into_panic()))
        .flatten()?;

        Ok(Self(connection))
    }

    /// Open a SQLite database in memory.
    ///
    /// # Errors
    ///
    /// Returns an error if there was a problem opening the database or initializing it.
    async fn open_in_memory() -> Result<Self, OpenError> {
        let connection = spawn_blocking(|| {
            let mut connection =
                rusqlite::Connection::open_in_memory().map_err(DatabaseError::new)?;
            init_db(&mut connection)?;
            Ok(connection)
        })
        .await
        .map_err(|error| OpenError::from_panic(error.into_panic()))
        .flatten()?;

        Ok(Self(connection))
    }

    /// Spawn a new thread, moving the connection to it.
    ///
    /// Returns the sender half of a channel for communicating with the connection and a handle for
    /// gracefully closing the connection.
    ///
    /// On close, the database is optimized.
    #[instrument(level = "trace", skip_all)]
    fn spawn(self, buffer: usize) -> (mpsc::Sender<CallFn>, CloseHandle) {
        let Self(mut connection) = self;

        let (queue_sender, mut queue) = mpsc::channel::<CallFn>(buffer);
        let (close_sender, mut close_receiver) = oneshot::channel();

        trace!("spawning database connection thread");
        let span = trace_span!("database_connection_thread").or_current();
        let join_handle = thread::spawn(move || {
            let _entered = span.entered();

            while let Some(f) = queue.blocking_recv() {
                f(&mut connection);
                if let Ok(()) | Err(TryRecvError::Closed) = close_receiver.try_recv() {
                    trace!("close signal received, closing queue");
                    queue.close();
                }
            }

            trace!("optimizing database before closing it");
            connection.pragma_update(None, "analysis_limit", 400_i32)?;
            connection.execute("PRAGMA optimize", ())?;
            connection.close().map_err(|(_, error)| error)
        });

        (
            queue_sender,
            CloseHandle {
                close_sender,
                join_handle,
            },
        )
    }
}

/// Initialize the database, setting PRAGMAs and running migrations.
///
/// # Errors
///
/// Returns an error if a PRAGMA setting cannot be set or a migration fails.
#[instrument(level = "debug", skip(connection))]
fn init_db(connection: &mut rusqlite::Connection) -> Result<(), InitError> {
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .map_err(DatabaseError::new)?;
    connection
        .pragma_update(None, "synchronous", "NORMAL")
        .map_err(DatabaseError::new)?;
    connection
        .pragma_update(None, "foreign_keys", "OFF")
        .map_err(DatabaseError::new)?;

    MIGRATIONS
        .to_latest(connection)
        .map_err(MigrationsError::new)?;

    connection
        .execute("PRAGMA foreign_key_check", ())
        .map_err(DatabaseError::new)?;
    connection
        .pragma_update(None, "foreign_keys", "ON")
        .map_err(DatabaseError::new)?;

    Ok(())
}

/// Handle for gracefully closing the [`rusqlite::Connection`].
#[derive(Debug)]
struct CloseHandle {
    /// Channel for signaling that the connection should stop receiving new tasks and close.
    close_sender: oneshot::Sender<()>,

    /// Handle to the thread the connection is in.
    join_handle: JoinHandle<Result<(), rusqlite::Error>>,
}

impl CloseHandle {
    /// Signal to the connection thread that it should be closed and wait for it to do so.
    ///
    /// No new tasks will be added to the queue, existing tasks will be executed until none remain.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection thread has panicked or there was a database error while
    /// the connection was closed.
    #[instrument(level = "trace", skip(self))]
    async fn close_and_join(self) -> Result<(), CloseError> {
        let Self {
            close_sender,
            join_handle,
        } = self;

        #[expect(
            clippy::let_underscore_must_use,
            reason = "receiver only dropped if the thread has panicked"
        )]
        let _ = close_sender.send(());

        trace!("waiting for connection thread to close");
        spawn_blocking(|| join_handle.join().map_err(CloseError::from_panic))
            .await
            .map_err(|error| CloseError::from_panic(error.into_panic()))??
            .map_err(|error| DatabaseError::new(error).into())
    }
}

/// An extension trait for [`Row`].
trait RowExt {
    /// Get a column value from the row and, if it is a string, parse it into another type.
    ///
    /// # Errors
    ///
    /// Returns an error if the index is out of bounds for the row, the value is not a string or
    /// `NULL`, or there is an error while parsing the value.
    fn parse_str<T>(&self, index: usize) -> Result<T, rusqlite::Error>
    where
        T: FromStr,
        T::Err: Error + Send + Sync + 'static;

    /// Get a column value from the row and, if it is a string, parse it into another type, or if it
    /// is `NULL`, return [`None`].
    ///
    /// # Errors
    ///
    /// Returns an error if the index is out of bounds for the row, the value is not a string, or
    /// there is an error while parsing the value.
    fn parse_str_or_none<T>(&self, index: usize) -> Result<Option<T>, rusqlite::Error>
    where
        T: FromStr,
        T::Err: Error + Send + Sync + 'static;
}

impl RowExt for Row<'_> {
    fn parse_str<T>(&self, index: usize) -> Result<T, rusqlite::Error>
    where
        T: FromStr,
        T::Err: Error + Send + Sync + 'static,
    {
        self.get_ref(index)?.as_str()?.parse().map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
        })
    }

    fn parse_str_or_none<T>(&self, index: usize) -> Result<Option<T>, rusqlite::Error>
    where
        T: FromStr,
        T::Err: Error + Send + Sync + 'static,
    {
        self.get_ref(index)?
            .as_str_or_null()?
            .map(str::parse)
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
            })
    }
}

#[cfg(test)]
mod tests {
    use tempfile::NamedTempFile;

    use super::*;

    /// Test all up and down migrations.
    #[test]
    fn migrations() -> Result<(), Box<dyn Error>> {
        let mut connection = rusqlite::Connection::open_in_memory()?;

        MIGRATIONS.to_latest(&mut connection)?;
        MIGRATIONS.to_version(&mut connection, 0)?;

        // Check that the database has no user defined tables.
        let tables = connection
            .prepare("SELECT type, name FROM sqlite_schema")?
            .query_map((), |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<Vec<(String, String)>, _>>()?;
        assert_eq!(&tables, &[]);

        Ok(())
    }

    /// Test [`Database::backup()`] by:
    ///
    /// 1. Opening an in-memory database.
    /// 2. Creating a table.
    /// 3. Inserting a value.
    /// 4. Backing up the database.
    /// 5. Opening the backup.
    /// 6. Reading the inserted value.
    #[tokio::test]
    async fn backup() -> Result<(), Box<dyn Error>> {
        let database = Database::open_in_memory(1).await?;
        database
            .call(|connection| {
                connection.execute_batch(
                    "CREATE TABLE test(int INTEGER); INSERT INTO test (int) VALUES (42);",
                )
            })
            .await??;

        let backup_file = NamedTempFile::new()?.into_temp_path();
        let backup_path = backup_file.to_string_lossy().into_owned();
        database.backup(backup_path).await?;

        let result: u8 = Database::open(backup_file.to_owned(), 1)
            .await?
            .call(|connection| connection.query_one("SELECT int FROM test", (), |row| row.get(0)))
            .await??;
        assert_eq!(result, 42);

        backup_file.close()?;
        Ok(())
    }
}
