use anyhow::ensure;
use coordinator_config::{DBSettings, SqliteConfigSerde};
use futures::future::BoxFuture;
use log::{error, warn};
use sole_writer::{Database, NoopObserver, OpenOptions};
use sqlx::{sqlite::SqliteRow, Row, SqliteConnection, SqlitePool};
use std::{env, fmt, sync::Arc, time::Duration as StdDuration};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

pub use sole_writer::{is_sqlite_busy, WriteError as DatabaseWriteError, Writer as DatabaseWriter};

pub const WRITE_QUEUE_CAPACITY: usize = 64;
pub const DATABASE_CLOSE_TIMEOUT: StdDuration = StdDuration::from_secs(15);

/// Outcome of a write transaction that may decide to roll back after making
/// tentative changes (for example, when a post-write deadline check trips)
/// while still returning a typed domain value `T` to its caller.
pub enum WriteDecision<T> {
    Commit(T),
    Rollback(T),
}

#[derive(Debug, Clone)]
pub enum SqliteMode {
    ReadWriteCreate, // rwc - Read + Write + Create if missing
    ReadWrite,       // rw  - Read + Write (must exist)
    ReadOnly,        // ro  - Read only (must exist)
    Memory,          // Legacy config variant; sole-writer uses file-backed WAL databases.
}

#[derive(Debug, Clone)]
pub enum SqliteCache {
    Shared,
    Private,
}

#[derive(Debug, Clone)]
pub enum JournalMode {
    WAL,
    DELETE,
    TRUNCATE,
    PERSIST,
    MEMORY,
    OFF,
}

#[derive(Debug, Clone)]
pub enum SynchronousMode {
    OFF,
    NORMAL,
    FULL,
    EXTRA,
}

#[derive(Debug, Clone)]
pub enum TempStore {
    Default,
    File,
    Memory,
}

#[derive(Debug, Clone)]
pub struct SqliteConfig {
    pub mode: SqliteMode,
    pub cache: SqliteCache,
    pub busy_timeout_ms: u32,
    pub journal_mode: JournalMode,
    pub synchronous: SynchronousMode,
    pub cache_size: i32,
    pub foreign_keys: bool,
    pub wal_autocheckpoint: Option<u32>,
    pub temp_store: TempStore,
    pub mmap_size: Option<u64>,
    pub page_size: Option<u32>,
}

impl SqliteConfig {
    pub fn from_env() -> Self {
        let mut config = Self::default();

        if let Ok(timeout) = env::var("SQLITE_BUSY_TIMEOUT_MS") {
            config.busy_timeout_ms = timeout.parse().unwrap_or(config.busy_timeout_ms);
        }

        if let Ok(cache_size) = env::var("SQLITE_CACHE_SIZE") {
            config.cache_size = cache_size.parse().unwrap_or(config.cache_size);
        }

        if let Ok(journal_mode) = env::var("SQLITE_JOURNAL_MODE") {
            config.journal_mode = match journal_mode.to_uppercase().as_str() {
                "WAL" => JournalMode::WAL,
                "DELETE" => JournalMode::DELETE,
                "TRUNCATE" => JournalMode::TRUNCATE,
                "PERSIST" => JournalMode::PERSIST,
                "MEMORY" => JournalMode::MEMORY,
                "OFF" => JournalMode::OFF,
                _ => config.journal_mode,
            };
        }

        if let Ok(sync_mode) = env::var("SQLITE_SYNCHRONOUS") {
            config.synchronous = match sync_mode.to_uppercase().as_str() {
                "OFF" => SynchronousMode::OFF,
                "NORMAL" => SynchronousMode::NORMAL,
                "FULL" => SynchronousMode::FULL,
                "EXTRA" => SynchronousMode::EXTRA,
                _ => config.synchronous,
            };
        }

        if let Ok(foreign_keys) = env::var("SQLITE_FOREIGN_KEYS") {
            config.foreign_keys = foreign_keys.parse().unwrap_or(config.foreign_keys);
        }

        config
    }

    pub fn development() -> Self {
        Self {
            busy_timeout_ms: 10000,
            cache_size: 100000,
            ..Default::default()
        }
    }

    pub fn production() -> Self {
        Self {
            synchronous: SynchronousMode::FULL,
            cache_size: 2000000,
            wal_autocheckpoint: Some(10000),
            mmap_size: Some(1073741824),
            ..Default::default()
        }
    }

    pub fn read_only() -> Self {
        Self {
            mode: SqliteMode::ReadOnly,
            cache: SqliteCache::Private,
            journal_mode: JournalMode::WAL,
            synchronous: SynchronousMode::OFF,
            foreign_keys: false,
            ..Default::default()
        }
    }

    pub fn testing() -> Self {
        Self {
            mode: SqliteMode::ReadWriteCreate,
            cache: SqliteCache::Private,
            journal_mode: JournalMode::WAL,
            synchronous: SynchronousMode::FULL,
            temp_store: TempStore::Memory,
            mmap_size: None,
            ..Default::default()
        }
    }

    /// Apply tuning pragmas on the sole writable connection inside `sole-writer`'s
    /// `migrate` hook. `sole-writer` itself enforces `journal_mode = WAL`,
    /// `synchronous = FULL`, `foreign_keys = ON`, and `busy_timeout = lock_wait`.
    async fn apply_writer_pragmas(&self, conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA cache_size = {}",
            self.cache_size
        )))
        .execute(&mut *conn)
        .await?;

        if let Some(checkpoint) = self.wal_autocheckpoint {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "PRAGMA wal_autocheckpoint = {checkpoint}"
            )))
            .execute(&mut *conn)
            .await?;
        }

        let temp_store = match self.temp_store {
            TempStore::Default => "DEFAULT",
            TempStore::File => "FILE",
            TempStore::Memory => "MEMORY",
        };
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA temp_store = {temp_store}"
        )))
        .execute(&mut *conn)
        .await?;

        if let Some(mmap_size) = self.mmap_size {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "PRAGMA mmap_size = {mmap_size}"
            )))
            .execute(&mut *conn)
            .await?;
        }

        Ok(())
    }
}

impl Default for SqliteConfig {
    fn default() -> Self {
        Self {
            mode: SqliteMode::ReadWriteCreate,
            cache: SqliteCache::Private,
            busy_timeout_ms: 5000,
            journal_mode: JournalMode::WAL,
            synchronous: SynchronousMode::FULL,
            cache_size: 1000000,
            foreign_keys: true,
            wal_autocheckpoint: Some(1000),
            temp_store: TempStore::Memory,
            mmap_size: Some(268435456), // 256MB
            page_size: Some(4096),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DatabasePoolConfig {
    pub read_max_connections: u32,
    pub read_min_connections: u32,
    pub write_max_connections: u32,
    pub write_min_connections: u32,
    pub idle_timeout_secs: u64,
    pub acquire_timeout_secs: u64,
    pub sqlite_config: SqliteConfig,
}

impl Default for DatabasePoolConfig {
    fn default() -> Self {
        Self {
            read_max_connections: 12,
            read_min_connections: 2,
            write_max_connections: 1,
            write_min_connections: 1,
            idle_timeout_secs: 600,
            acquire_timeout_secs: 15,
            sqlite_config: SqliteConfig::default(),
        }
    }
}

impl DatabasePoolConfig {
    pub fn development() -> Self {
        Self {
            read_max_connections: 5,
            write_max_connections: 1,
            sqlite_config: SqliteConfig::development(),
            ..Default::default()
        }
    }

    pub fn production() -> Self {
        Self {
            read_max_connections: 20,
            read_min_connections: 5,
            write_max_connections: 1,
            write_min_connections: 1,
            acquire_timeout_secs: 30,
            sqlite_config: SqliteConfig::production(),
            ..Default::default()
        }
    }

    pub fn testing() -> Self {
        Self {
            read_max_connections: 2,
            write_max_connections: 1,
            acquire_timeout_secs: 5,
            sqlite_config: SqliteConfig::testing(),
            ..Default::default()
        }
    }
}

impl From<SqliteConfigSerde> for SqliteConfig {
    fn from(config: SqliteConfigSerde) -> Self {
        Self {
            mode: match config.mode.as_str() {
                "ReadWriteCreate" => SqliteMode::ReadWriteCreate,
                "ReadWrite" => SqliteMode::ReadWrite,
                "ReadOnly" => SqliteMode::ReadOnly,
                "Memory" => SqliteMode::Memory,
                _ => SqliteMode::ReadWriteCreate,
            },
            cache: match config.cache.as_str() {
                "Shared" => SqliteCache::Shared,
                "Private" => SqliteCache::Private,
                _ => SqliteCache::Private,
            },
            busy_timeout_ms: config.busy_timeout_ms,
            journal_mode: match config.journal_mode.as_str() {
                "WAL" => JournalMode::WAL,
                "DELETE" => JournalMode::DELETE,
                "TRUNCATE" => JournalMode::TRUNCATE,
                "PERSIST" => JournalMode::PERSIST,
                "MEMORY" => JournalMode::MEMORY,
                "OFF" => JournalMode::OFF,
                _ => JournalMode::WAL,
            },
            synchronous: match config.synchronous.as_str() {
                "OFF" => SynchronousMode::OFF,
                "NORMAL" => SynchronousMode::NORMAL,
                "FULL" => SynchronousMode::FULL,
                "EXTRA" => SynchronousMode::EXTRA,
                _ => SynchronousMode::FULL,
            },
            cache_size: config.cache_size,
            foreign_keys: config.foreign_keys,
            wal_autocheckpoint: config.wal_autocheckpoint,
            temp_store: match config.temp_store.as_str() {
                "Default" => TempStore::Default,
                "File" => TempStore::File,
                "Memory" => TempStore::Memory,
                _ => TempStore::Memory,
            },
            mmap_size: config.mmap_size,
            page_size: config.page_size,
        }
    }
}

impl From<DBSettings> for DatabasePoolConfig {
    fn from(config: DBSettings) -> Self {
        Self {
            read_max_connections: config.read_max_connections,
            read_min_connections: config.read_min_connections,
            write_max_connections: config.write_max_connections,
            write_min_connections: config.write_min_connections,
            idle_timeout_secs: config.idle_timeout_secs,
            acquire_timeout_secs: config.acquire_timeout_secs,
            sqlite_config: config.sqlite_config.into(),
        }
    }
}

static COMPETITIONS_MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations/competitions");
static USERS_MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations/users");

pub enum DatabaseType {
    Competitions,
    Users,
}

#[cfg(test)]
struct TestWriter {
    writer: tokio::sync::Mutex<Option<DatabaseWriter>>,
}

#[cfg(test)]
impl TestWriter {
    fn new(writer: DatabaseWriter) -> Self {
        Self {
            writer: tokio::sync::Mutex::new(Some(writer)),
        }
    }

    async fn close(&self) -> anyhow::Result<()> {
        let mut guard = self.writer.lock().await;
        if let Some(writer) = guard.take() {
            let shutdown = tokio_util::sync::CancellationToken::new();
            shutdown.cancel();
            match tokio::time::timeout(DATABASE_CLOSE_TIMEOUT, writer.run(shutdown)).await {
                Ok(result) => result?,
                Err(_) => {
                    return Err(anyhow::anyhow!(
                        "Database writer did not drain before shutdown timeout"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Application handle onto a [`sole_writer::Database`].
///
/// Reads run concurrently on an enforced read-only pool (`read_only(true)` +
/// `PRAGMA query_only = ON`), readiness probes use a dedicated health
/// connection, and writes serialize through the sole writer in `BEGIN IMMEDIATE`
/// transactions via [`DBConnection::write`] (used by `#[sole_writer::write]`),
/// [`DBConnection::write_or_rollback`], or [`DBConnection::execute_write`].
#[derive(Clone)]
pub struct DBConnection {
    pub database_name: String,
    pub database_path: String,
    db: Database,
    #[cfg(test)]
    test_writer: Option<Arc<TestWriter>>,
}

impl fmt::Debug for DBConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DBConnection")
            .field("database_name", &self.database_name)
            .field("database_path", &self.database_path)
            .finish_non_exhaustive()
    }
}

impl DBConnection {
    /// Open `<path>/<db_name>.db`, apply writer pragmas and migrations, and
    /// return the cloneable handle alongside its sole [`DatabaseWriter`].
    pub async fn open(
        path: &str,
        db_name: &str,
        database_pool_config: DatabasePoolConfig,
        db_type: DatabaseType,
    ) -> anyhow::Result<(Self, DatabaseWriter)> {
        ensure!(
            database_pool_config.read_max_connections > 0
                && database_pool_config.read_min_connections
                    <= database_pool_config.read_max_connections
                && database_pool_config.acquire_timeout_secs > 0,
            "Reader pool bounds and acquisition timeout must be positive and consistent"
        );
        if database_pool_config.write_max_connections != 1
            || database_pool_config.write_min_connections != 1
        {
            warn!(
                "SQLite uses one writable connection; legacy write pool size settings are ignored"
            );
        }

        let database_path = format!("{}/{}.db", path, db_name);
        let migrator = match db_type {
            DatabaseType::Competitions => &COMPETITIONS_MIGRATOR,
            DatabaseType::Users => &USERS_MIGRATOR,
        };
        let sqlite_config = database_pool_config.sqlite_config.clone();
        let lock_wait = StdDuration::from_millis(sqlite_config.busy_timeout_ms.max(1) as u64);
        let options = OpenOptions::new(&database_path, WRITE_QUEUE_CAPACITY)
            .reader_max_connections(database_pool_config.read_max_connections)
            .lock_wait(lock_wait);

        let (db, writer) = Database::open(
            options,
            async move |conn| {
                sqlite_config.apply_writer_pragmas(conn).await?;
                migrator.run_direct(None, conn, false).await?;
                Ok(())
            },
            Arc::new(NoopObserver),
        )
        .await?;

        Ok((
            Self {
                database_name: db_name.to_string(),
                database_path,
                db,
                #[cfg(test)]
                test_writer: None,
            },
            writer,
        ))
    }

    /// Convenience constructor for unit tests: opens the database (whose sole
    /// writer actor starts inside `sole_writer::Database::open`) and stores its
    /// [`DatabaseWriter`] handle so [`DBConnection::close`] drains and
    /// checkpoints synchronously.
    #[cfg(test)]
    pub async fn new(
        path: &str,
        db_name: &str,
        database_pool_config: DatabasePoolConfig,
        db_type: DatabaseType,
    ) -> anyhow::Result<Self> {
        let (mut conn, writer) = Self::open(path, db_name, database_pool_config, db_type).await?;
        conn.test_writer = Some(Arc::new(TestWriter::new(writer)));
        Ok(conn)
    }

    #[cfg(test)]
    pub async fn close(self) -> anyhow::Result<()> {
        if let Some(writer) = &self.test_writer {
            writer.close().await?;
        }
        Ok(())
    }

    pub fn stop_readiness(&self) {
        self.db.stop_readiness();
    }

    pub fn is_writer_closed(&self) -> bool {
        self.db.mutations().is_closed()
    }

    pub async fn ping(&self) -> Result<(), sqlx::Error> {
        if self.db.mutations().is_closed() || !self.db.is_ready().await {
            return Err(sqlx::Error::PoolClosed);
        }
        Ok(())
    }

    /// Run PRAGMA quick_check to verify database page structure integrity.
    /// Returns Ok(()) if healthy, Err if corruption is detected.
    pub async fn quick_check(&self) -> Result<(), sqlx::Error> {
        let result: String = sqlx::query_scalar("PRAGMA quick_check;")
            .fetch_one(self.db.readers())
            .await?;
        if result != "ok" {
            error!(
                "{}: PRAGMA quick_check failed: {}",
                self.database_name, result
            );
            return Err(sqlx::Error::Protocol(format!(
                "Database integrity check failed: {}",
                result
            )));
        }
        Ok(())
    }

    /// Returns a reference to the enforced read-only pool (`query_only = ON`).
    pub fn read(&self) -> &SqlitePool {
        self.db.readers()
    }

    /// Admit a transactional write closure directly to the sole writer.
    /// Compatible with `#[sole_writer::write(db = self.db, conn)]` and
    /// `#[sole_writer::write(conn)]`.
    pub async fn write<T, E, F>(&self, apply: F) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<DatabaseWriteError> + Send + 'static,
        F: for<'c> FnOnce(&'c mut SqliteConnection, OffsetDateTime) -> BoxFuture<'c, Result<T, E>>
            + Send
            + 'static,
    {
        self.db.write(apply).await
    }

    /// Run a write closure inside one sole-writer `BEGIN IMMEDIATE` transaction.
    /// Commits on `Ok(value)` and rolls back automatically on `Err(sqlx::Error)`.
    pub async fn execute_write<T, F>(&self, operation: F) -> Result<T, DatabaseWriteError>
    where
        T: Send + 'static,
        F: for<'c> FnOnce(&'c mut SqliteConnection) -> BoxFuture<'c, Result<T, sqlx::Error>>
            + Send
            + 'static,
    {
        self.db
            .write(move |conn, _| {
                Box::pin(async move { operation(conn).await.map_err(DatabaseWriteError::from) })
            })
            .await
    }

    /// Run a write closure inside one sole-writer `BEGIN IMMEDIATE` transaction
    /// that may choose [`WriteDecision::Rollback`] to roll back all tentative
    /// changes while still returning a typed domain value `T`.
    pub async fn write_or_rollback<T, F>(&self, operation: F) -> Result<T, DatabaseWriteError>
    where
        T: Send + 'static,
        F: for<'c> FnOnce(
                &'c mut SqliteConnection,
                OffsetDateTime,
            ) -> BoxFuture<'c, Result<WriteDecision<T>, sqlx::Error>>
            + Send
            + 'static,
    {
        enum RollbackOrError<T> {
            Rollback(T),
            Write(DatabaseWriteError),
        }

        impl<T> From<DatabaseWriteError> for RollbackOrError<T> {
            fn from(error: DatabaseWriteError) -> Self {
                Self::Write(error)
            }
        }

        impl<T> From<sqlx::Error> for RollbackOrError<T> {
            fn from(error: sqlx::Error) -> Self {
                Self::Write(DatabaseWriteError::from(error))
            }
        }

        let outcome: Result<T, RollbackOrError<T>> = self
            .db
            .write(move |conn, now| {
                Box::pin(async move {
                    match operation(conn, now).await? {
                        WriteDecision::Commit(value) => Ok(value),
                        WriteDecision::Rollback(value) => Err(RollbackOrError::Rollback(value)),
                    }
                })
            })
            .await;

        match outcome {
            Ok(value) | Err(RollbackOrError::Rollback(value)) => Ok(value),
            Err(RollbackOrError::Write(error)) => Err(error),
        }
    }
}

pub fn parse_required_datetime(
    row: &SqliteRow,
    column: &str,
) -> Result<OffsetDateTime, sqlx::Error> {
    let date_str: String = row.get(column);
    OffsetDateTime::parse(&date_str, &Rfc3339).map_err(|e| sqlx::Error::ColumnDecode {
        index: column.to_string(),
        source: Box::new(e),
    })
}

pub fn parse_optional_datetime(
    row: &SqliteRow,
    column: &str,
) -> Result<Option<OffsetDateTime>, sqlx::Error> {
    row.get::<Option<String>, _>(column)
        .map(|s| OffsetDateTime::parse(&s, &Rfc3339))
        .transpose()
        .map_err(|e| sqlx::Error::ColumnDecode {
            index: column.to_string(),
            source: Box::new(e),
        })
}

pub fn parse_optional_sqlite_datetime(
    row: &SqliteRow,
    column: &str,
) -> Result<Option<OffsetDateTime>, sqlx::Error> {
    row.get::<Option<String>, _>(column)
        .map(|s| {
            // SQLite datetime format: "YYYY-MM-DD HH:MM:SS"
            // Parse as UTC since SQLite doesn't include timezone info
            let format = time::format_description::parse_borrowed::<1>(
                "[year]-[month]-[day] [hour]:[minute]:[second]",
            )
            .map_err(|e| sqlx::Error::ColumnDecode {
                index: column.to_string(),
                source: Box::new(e),
            })?;

            let pdt = time::PrimitiveDateTime::parse(&s, &format).map_err(|e| {
                sqlx::Error::ColumnDecode {
                    index: column.to_string(),
                    source: Box::new(e),
                }
            })?;

            Ok(pdt.assume_utc())
        })
        .transpose()
}

pub fn parse_optional_blob_json<T>(row: &SqliteRow, column: &str) -> Result<Option<T>, sqlx::Error>
where
    T: serde::de::DeserializeOwned,
{
    let bytes: Option<Vec<u8>> = row.get(column);
    match bytes {
        Some(data) => {
            let parsed = serde_json::from_slice(&data).map_err(|e| sqlx::Error::ColumnDecode {
                index: column.to_string(),
                source: Box::new(e),
            })?;
            Ok(Some(parsed))
        }
        None => Ok(None),
    }
}

pub fn parse_required_blob_json<T>(row: &SqliteRow, column: &str) -> Result<T, sqlx::Error>
where
    T: serde::de::DeserializeOwned,
{
    let bytes: Vec<u8> = row.get(column);
    serde_json::from_slice(&bytes).map_err(|e| sqlx::Error::ColumnDecode {
        index: column.to_string(),
        source: Box::new(e),
    })
}

#[cfg(test)]
mod tests;
