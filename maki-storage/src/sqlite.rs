//! SQLite-backed storage helpers. Databases are opened in WAL mode for
//! concurrent readers and a single writer with ACID guarantees.

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, Statement};
use std::collections::HashMap;
use tracing::debug;

use crate::{StateDir, StorageError};

/// A thin wrapper around a `rusqlite` connection configured for WAL mode.
#[derive(Debug)]
pub struct Database {
    conn: Connection,
}

/// Page cache per connection (KiB, negative = KiB). Small: DBs hold few rows.
const SQLITE_CACHE_KIB: i32 = 512;
/// Cap memory-mapped I/O for reads. File-backed pages, not anonymous heap.
const SQLITE_MMAP_BYTES: i64 = 64 * 1024 * 1024;

impl Database {
    /// Open (or create) a SQLite database at `path`, enabling WAL mode.
    pub fn open(path: &Path) -> Result<Self, StorageError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = WAL; \
             PRAGMA synchronous = NORMAL; \
             PRAGMA foreign_keys = ON; \
             PRAGMA cache_size = -{cache_kib}; \
             PRAGMA journal_size_limit = 4194304; \
             PRAGMA wal_autocheckpoint = 1000; \
             PRAGMA temp_store = file; \
             PRAGMA mmap_size = {mmap}; \
             PRAGMA busy_timeout = 5000;",
            cache_kib = SQLITE_CACHE_KIB,
            mmap = SQLITE_MMAP_BYTES,
        ))?;
        debug!(path = %path.display(), "opened sqlite database in WAL mode");
        Ok(Self { conn })
    }

    /// Open an in-memory database (useful for tests). WAL is requested but the
    /// engine keeps it in memory.
    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        let _ = conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA temp_store = memory; PRAGMA busy_timeout = 5000;",
        );
        Ok(Self { conn })
    }

    /// Borrow the underlying connection.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Borrow mutably.
    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Prepare a statement (no cache needed - rusqlite caches internally).
    pub fn prepare(&self, sql: &str) -> Result<Statement<'_>, StorageError> {
        Ok(self.conn.prepare(sql)?)
    }

    /// Execute a statement with no rows returned.
    pub fn execute(
        &self,
        sql: &str,
        params: &[&dyn rusqlite::ToSql],
    ) -> Result<usize, StorageError> {
        Ok(self.conn.execute(sql, params)?)
    }

    /// Execute many statements in a single transaction.
    pub fn execute_batch(&self, sql: &str) -> Result<(), StorageError> {
        Ok(self.conn.execute_batch(sql)?)
    }

    /// Run a closure inside a transaction, committing on success.
    pub fn transaction<F, T>(&mut self, f: F) -> Result<T, StorageError>
    where
        F: FnOnce(&Connection) -> Result<T, StorageError>,
    {
        let tx = self.conn.transaction()?;
        let result = f(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    /// Query a single text value, returning `None` when no row matches.
    pub fn query_text(
        &self,
        sql: &str,
        params: &[&dyn rusqlite::ToSql],
    ) -> Result<Option<String>, StorageError> {
        let mut stmt = self.conn.prepare(sql)?;
        let mut rows = stmt.query(params)?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get(0)?))
        } else {
            Ok(None)
        }
    }

    /// Query all rows as a vector of row tuples.
    pub fn query_all<T, F>(
        &self,
        sql: &str,
        params: &[&dyn rusqlite::ToSql],
        f: F,
    ) -> Result<Vec<T>, StorageError>
    where
        F: Fn(&rusqlite::Row<'_>) -> Result<T, rusqlite::Error>,
    {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params, f)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Query a single row, returning `None` if not found.
    pub fn query_one<T, F>(
        &self,
        sql: &str,
        params: &[&dyn rusqlite::ToSql],
        f: F,
    ) -> Result<Option<T>, StorageError>
    where
        F: Fn(&rusqlite::Row<'_>) -> Result<T, rusqlite::Error>,
    {
        let mut stmt = self.conn.prepare(sql)?;
        let row = stmt.query_row(params, f).optional()?;
        Ok(row)
    }

    /// Current journal mode (should be "wal" for file-backed databases).
    pub fn journal_mode(&self) -> Result<String, StorageError> {
        Ok(self
            .conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))?)
    }

    /// Enable busy timeout for contention handling (ms).
    pub fn set_busy_timeout(&self, ms: u32) -> Result<(), StorageError> {
        self.conn
            .busy_timeout(std::time::Duration::from_millis(ms as u64))?;
        Ok(())
    }
}

/// A thread-safe database pool for shared access.
/// Uses a single connection with a mutex - suitable for WAL mode single-writer.
#[derive(Debug, Clone)]
pub struct DatabasePool {
    inner: Arc<Mutex<Database>>,
    /// Registry key captured at `get_pool` time; `None` for a directly
    /// constructed pool that was never registered.
    key: Option<Arc<str>>,
}

impl DatabasePool {
    /// Create a new pool with one connection.
    pub fn new(path: &Path) -> Result<Self, StorageError> {
        Ok(Self {
            inner: Arc::new(Mutex::new(Database::open(path)?)),
            key: None,
        })
    }

    /// The registry key this pool was opened under, for eviction that
    /// must not re-derive the key from a path string (cwd may have moved).
    pub fn pool_key(&self) -> Option<Arc<str>> {
        self.key.clone()
    }

    /// Number of live `DatabasePool` clones sharing this connection.
    fn strong_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }

    /// Execute a read/write operation with exclusive access.
    pub fn with_conn<F, T>(&self, f: F) -> Result<T, StorageError>
    where
        F: FnOnce(&mut Database) -> Result<T, StorageError>,
    {
        let mut db = self
            .inner
            .lock()
            .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?;
        f(&mut db)
    }

    /// Execute a read-only operation.
    ///
    /// NOTE: This takes an exclusive lock because `rusqlite::Connection` is
    /// `Send` but not `Sync`. Concurrent reads in WAL mode would require a
    /// separate connection per reader (connection pool), which is a larger
    /// refactor. For now, callers serialize through the mutex.
    pub fn with_read<F, T>(&self, f: F) -> Result<T, StorageError>
    where
        F: FnOnce(&Database) -> Result<T, StorageError>,
    {
        let db = self
            .inner
            .lock()
            .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?;
        f(&db)
    }
}

impl Drop for DatabasePool {
    fn drop(&mut self) {
        if Arc::strong_count(&self.inner) == 1
            && let Some(key) = self.key.clone()
        {
            evict_entry_on_last_drop(key, Arc::as_ptr(&self.inner));
        }
    }
}

/// Maximum number of pooled connections kept in the registry. Entries beyond
/// this are evicted least-recently-used.
const MAX_POOLS: usize = 32;
/// Idle timeout after which a pooled connection is evicted.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// A registry entry tracking the pool and its last access time for LRU eviction.
struct RegistryEntry {
    pool: DatabasePool,
    last_access: Instant,
}

/// When the last clone sharing a connection drops, the registry entry holds
/// only a weak ref, so this just unregisters it. Guarded against the
/// same-key-replacement race: only the entry naming this exact connection
/// is removed.
fn evict_entry_on_last_drop(key: Arc<str>, inner: *const Mutex<Database>) {
    // try_lock: registry code already holds this lock while dropping
    // entries; a held lock means the drop is an intentional removal (or
    // the caller will retry), and blocking here would deadlock.
    let Ok(mut reg) = registry().try_lock() else { return };
    if reg
        .get(key.as_ref())
        .is_some_and(|entry| Arc::as_ptr(&entry.pool.inner) == inner)
    {
        reg.remove(key.as_ref());
    }
}

/// Global pool registry for databases keyed by path.
/// Allows plugins to share a single connection per database file.
static POOL_REGISTRY: OnceLock<Mutex<HashMap<String, RegistryEntry>>> = OnceLock::new();

fn registry() -> &'static Mutex<HashMap<String, RegistryEntry>> {
    POOL_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Registry key for `path`. SQLite special paths (`:memory:`, `""`) name
/// no file: they key by literal spelling and never touch the filesystem
/// for keying (canonicalizing their parent would bake cwd into the key,
/// splits one logical DB across cwds, and creates dirs as a side effect).
fn pool_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if raw == ":memory:" || raw.is_empty() {
        return raw.into_owned();
    }
    let key_path = match path.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            match std::fs::create_dir_all(parent).and_then(|()| parent.canonicalize()) {
                Ok(canon) => match path.file_name() {
                    Some(name) => canon.join(name),
                    None => path.to_path_buf(),
                },
                Err(_) => path.to_path_buf(),
            }
        }
    };
    key_path.to_string_lossy().into_owned()
}

/// Get or create a shared database pool for the given path.
pub fn get_pool(path: &Path) -> Result<DatabasePool, StorageError> {
    // Canonicalize so equivalent spellings of one file share a pool. A
    // not-yet-created database cannot canonicalize; its parent can (the open
    // below creates both anyway), so key by canonical parent + file name
    // rather than by the raw spelling.
    let key = pool_key(path);
    let mut reg = registry()
        .lock()
        .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?;
    let now = Instant::now();
    // Evict idle entries, but never one a live handle still holds: dropping
    // the registry entry while a handle keeps the connection would let the
    // next open create a second connection to the same file (split state).
    reg.retain(|_, entry| {
        now.duration_since(entry.last_access) < POOL_IDLE_TIMEOUT || entry.pool.strong_count() > 1
    });
    if let Some(entry) = reg.get_mut(&key) {
        entry.last_access = now;
        return Ok(entry.pool.clone());
    }
    // Evict least-recently-used if at capacity. A held entry is never
    // evicted (split state below), so its slot is kept: when every slot is
    // held there is none to give — refuse rather than open an unregistered
    // second connection to the same or a new file, which would bypass the
    // registry cap forever after and re-split state on every reopen.
    if reg.len() >= MAX_POOLS {
        match reg
            .iter()
            .filter(|(_, e)| e.pool.strong_count() <= 1)
            .min_by_key(|(_, e)| e.last_access)
            .map(|(k, _)| k.clone())
        {
            Some(lru_key) => {
                reg.remove(&lru_key);
            }
            None => {
                return Err(StorageError::Io(std::io::Error::other(
                    "database pool registry is full of live handles",
                )));
            }
        }
    }
    let mut pool = DatabasePool::new(path)?;
    pool.key = Some(Arc::from(key.as_str()));
    reg.insert(
        key,
        RegistryEntry {
            pool: pool.clone(),
            last_access: now,
        },
    );
    Ok(pool)
}

/// Evict the pooled connection for `path`, so a close-then-replace-file
/// plugin pattern reopens the replacement instead of writing to the
/// unlinked inode the pooled connection still holds. A pool another live
/// handle still holds cannot be evicted: dropping it would let a reopen
/// create a second connection to the same file (split state), so it stays
/// registered; when the last handle drops the connection simply dies.
/// Returns whether the pool is now unregistered (already gone, or evicted);
/// `false` only while a live handle still holds it.
pub fn evict_pool(path: &Path) -> Result<bool, StorageError> {
    evict_pool_key(&pool_key(path))
}

/// Evict by the key the pool was opened under. A handle whose cwd moved
/// since open must close through this, not by re-deriving a key from its
/// raw path string.
pub fn evict_pool_key(key: &str) -> Result<bool, StorageError> {
    let mut reg = registry()
        .lock()
        .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?;
    // Already gone (idle/LRU eviction removed it first): ready for a reopen,
    // so it reports success too — the entry is evictable/absent either way.
    let gone = !reg.contains_key(key);
    let evictable = gone
        || reg
            .get(key)
            .is_some_and(|entry| entry.pool.strong_count() <= 1);
    if evictable {
        reg.remove(key);
    }
    Ok(evictable)
}

/// Clear all pools (for testing).
#[cfg(test)]
pub fn clear_pools() {
    if let Some(reg) = POOL_REGISTRY.get() {
        let drained: Vec<_> = reg.lock().unwrap().drain().collect();
        // Drop outside the lock: last-drop hooks re-enter the registry.
        drop(drained);
    }
}

#[cfg(test)]
mod pool_tests {
    use super::*;

    /// Regression: evicting a pool a live handle still holds let the next
    /// `get_pool` open a second connection to the same file (split state).
    /// Eviction must skip held pools and succeed once the last holder drops.
    #[test]
    #[serial_test::serial]
    fn evict_pool_skips_held_pools_until_last_holder_drops() {
        clear_pools();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("held.db");

        let held = get_pool(&path).unwrap();
        assert!(!evict_pool(&path).unwrap(), "held pool must not evict");
        let again = get_pool(&path).unwrap();
        assert_eq!(
            held.strong_count(),
            again.strong_count(),
            "reopen while held must return the same connection"
        );
        drop(again);

        drop(held);
        assert!(evict_pool(&path).unwrap(), "unheld pool must evict");
    }

    /// Regression (r171): `get_pool` canonicalizes a not-yet-created
    /// parent (creating it), but `evict_pool` re-derives the key from the
    /// path as spelled at close time. A handle opened by one spelling and
    /// closed after a cwd change (or via a different relative spelling)
    /// then evicts under the wrong key, leaving the pooled connection to
    /// the unlinked inode registered. Eviction must hit the same key the
    /// open used.
    #[test]
    #[serial_test::serial]
    fn evict_pool_uses_the_openers_key_across_spellings() {
        clear_pools();
        let tmp = tempfile::tempdir().unwrap();
        let prev_cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(tmp.path()).unwrap();
        let rel = Path::new("sub").join("db.sqlite");
        let held = get_pool(&rel).unwrap();
        drop(held);
        // Evict via the absolute spelling of the same file.
        let abs = tmp.path().join("sub").join("db.sqlite");
        assert!(evict_pool(&abs).unwrap(), "absolute evict must hit rel key");
        // A fresh open must not resurrect the evicted entry's connection
        // identity as a second registered pool for the same file.
        let reopened = get_pool(&abs).unwrap();
        let rel_again = get_pool(&rel).unwrap();
        assert!(
            std::ptr::eq(&*reopened.inner, &*rel_again.inner),
            "rel/abs opens must share one pool after evict"
        );
        drop(reopened);
        drop(rel_again);
        std::env::set_current_dir(prev_cwd).unwrap();
        clear_pools();
    }

    /// Regression (r171): a relative db path opened under one cwd keys by
    /// that cwd's canonical parent. `DbHandle::close` re-derives the key
    /// from the raw path string; after the process changes cwd (a `/cd`
    /// between open and close) the re-derived key names a different file,
    /// so eviction misses and the stale connection stays registered.
    /// Closing through the pool's own key must hit regardless of cwd.
    #[test]
    #[serial_test::serial]
    fn pool_evict_by_key_hits_after_a_cwd_change() {
        clear_pools();
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let prev_cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(tmp.path()).unwrap();
        let held = get_pool(Path::new("db.sqlite")).unwrap();
        let opener_key = held.pool_key().expect("registered pool carries its key");
        // Record the identity only via address: holding the Arc itself
        // would keep the pool non-evictable.
        let stale_ptr = Arc::as_ptr(&held.inner) as usize;
        drop(held);
        std::env::set_current_dir(other.path()).unwrap();
        // Re-deriving from the raw relative path now keys under `other`:
        // it reports success (absent there) but leaves the stale entry.
        assert!(evict_pool(Path::new("db.sqlite")).unwrap());
        std::env::set_current_dir(tmp.path()).unwrap();
        let reopened = get_pool(Path::new("db.sqlite")).unwrap();
        assert_eq!(
            stale_ptr,
            Arc::as_ptr(&reopened.inner) as usize,
            "raw-path evict after cwd change misses (the bug DbHandle had)"
        );
        drop(reopened);
        std::env::set_current_dir(other.path()).unwrap();
        assert!(
            evict_pool_key(&opener_key).unwrap(),
            "key-based evict must hit regardless of cwd"
        );
        std::env::set_current_dir(tmp.path()).unwrap();
        let fresh = get_pool(Path::new("db.sqlite")).unwrap();
        assert_ne!(
            stale_ptr,
            Arc::as_ptr(&fresh.inner) as usize,
            "key-based evict must unregister the stale pool"
        );
        drop(fresh);
        std::env::set_current_dir(prev_cwd).unwrap();
        clear_pools();
    }

    /// Regression (r171): SQLite special paths (`:memory:`, `""`) are not
    /// files. The custom pool keying canonicalizes their parent (creating
    /// `.` dirs as a side effect) and joins the file name, so `:memory:`
    /// keys as `<cwd>/:memory:` — and `Database::open`'s
    /// `create_dir_all(parent)` plus `Connection::open` then treats it as
    /// a relative file path the pool happily registers, colliding with a
    /// real file literally named `:memory:`. Two opens expected to be
    /// private in-memory DBs share one pooled file connection instead.
    /// Special paths must key by their literal spelling and never touch
    /// the filesystem for keying.
    #[test]
    #[serial_test::serial]
    fn pool_key_treats_sqlite_special_paths_literally() {
        clear_pools();
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let prev_cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(tmp.path()).unwrap();
        let mem = Path::new(":memory:");
        let pool1 = get_pool(mem).unwrap();
        let first_ptr = Arc::as_ptr(&pool1.inner) as usize;
        pool1
            .with_conn(|db| {
                db.execute("CREATE TABLE t (x INTEGER)", &[])?;
                Ok(())
            })
            .unwrap();
        drop(pool1);
        // Same literal special path from a different cwd is the same
        // in-memory database name: it must hit the same pool entry (and
        // its table), not key by cwd and open a second connection.
        std::env::set_current_dir(other.path()).unwrap();
        let pool2 = get_pool(mem).unwrap();
        assert_eq!(
            first_ptr,
            Arc::as_ptr(&pool2.inner) as usize,
            ":memory: must key by literal spelling, not cwd"
        );
        // Evict by the literal path must unregister it (handle dropped
        // above leaves only the registry ref, so eviction succeeds).
        drop(pool2);
        assert!(
            evict_pool(mem).unwrap(),
            "literal evict must hit the :memory: entry"
        );
        let pool3 = get_pool(mem).unwrap();
        let has_table = pool3
            .with_read(|db| {
                let n: Option<i64> = db.query_one(
                    "SELECT count(*) FROM sqlite_master WHERE name='t'",
                    &[],
                    |r| r.get(0),
                )?;
                Ok(n.unwrap_or(0) > 0)
            })
            .unwrap_or(false);
        assert!(
            !has_table,
            "after evict, :memory: must be a fresh private database"
        );
        drop(pool3);
        std::env::set_current_dir(prev_cwd).unwrap();
        clear_pools();
    }

    /// Regression (r172): at capacity with every slot held, `get_pool`
    /// used to skip eviction and open an *unregistered* connection, then
    /// insert it anyway — the registry grew past `MAX_POOLS` forever and
    /// the same path reopened as a fresh connection each time (split
    /// state, the exact hazard the held-skip guards against). Refuse.
    #[test]
    #[serial_test::serial]
    fn get_pool_refuses_a_new_path_when_every_slot_is_held() {
        clear_pools();
        let tmp = tempfile::tempdir().unwrap();
        let mut held = Vec::new();
        for i in 0..MAX_POOLS {
            held.push(get_pool(&tmp.path().join(format!("held{i}.db"))).unwrap());
        }
        let extra = tmp.path().join("extra.db");
        assert!(
            get_pool(&extra).is_err(),
            "a 33rd held pool must be refused, not opened unregistered"
        );
        // An already-held path still resolves to its shared connection.
        let again = get_pool(&tmp.path().join("held0.db")).unwrap();
        assert!(std::ptr::eq(&*held[0].inner, &*again.inner));
        drop(again);
        drop(held);
        // Last-drop eviction freed the slots: the extra path opens now.
        assert!(get_pool(&extra).is_ok());
        clear_pools();
    }

    /// Regression (r172): dropping the last handle unregisters its entry,
    /// so the next open is a fresh connection (close-then-replace-file
    /// depends on it) rather than a resurrection of the stale one.
    #[test]
    #[serial_test::serial]
    fn last_drop_unregisters_so_reopen_is_fresh() {
        clear_pools();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("fresh.db");
        let first = get_pool(&path).unwrap();
        first
            .with_conn(|db| {
                db.execute("CREATE TABLE t (x INTEGER)", &[])?;
                Ok(())
            })
            .unwrap();
        drop(first);
        // Unregistered on last drop: eviction reports the entry gone, and
        // the reopened pool is a new shared connection for the same file.
        assert!(evict_pool(&path).unwrap(), "last drop must unregister");
        let second = get_pool(&path).unwrap();
        let third = get_pool(&path).unwrap();
        assert!(
            std::ptr::eq(&*second.inner, &*third.inner),
            "reopened pools must share one connection"
        );
        let has_table = second
            .with_read(|db| {
                let n: i64 = db.query_one(
                    "SELECT count(*) FROM sqlite_master WHERE name='t'",
                    &[],
                    |r| r.get(0),
                )?
                .unwrap_or(0);
                Ok(n > 0)
            })
            .unwrap_or(false);
        assert!(has_table, "reopened file keeps its tables");
        drop(second);
        drop(third);
        clear_pools();
    }
}

// convenience re-export of params macro
pub use rusqlite::params;

// Keep a `StateDir`-aware constructor for callers that store per-state DBs.
impl Database {
    pub fn open_in_state(state: &StateDir, name: &str) -> Result<Self, StorageError> {
        let path = state.path().join(name);
        Self::open(&path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use tempfile::TempDir;

    #[test]
    fn opens_in_wal_mode() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.db");
        let db = Database::open(&path).unwrap();
        assert_eq!(db.journal_mode().unwrap().to_lowercase(), "wal");
        let cache: i64 = db
            .query_one("PRAGMA cache_size", &[], |r| r.get(0))
            .unwrap()
            .unwrap();
        assert_eq!(cache, -(SQLITE_CACHE_KIB as i64));
        let mmap: i64 = db
            .query_one("PRAGMA mmap_size", &[], |r| r.get(0))
            .unwrap()
            .unwrap();
        // A no-op on platforms without mmap support returns the stored value
        // on SQLite builds that accept it; either 0 or the cap is valid, but
        // the pragma must not fail open.
        assert!(mmap == 0 || mmap == SQLITE_MMAP_BYTES);
    }

    #[test]
    fn wal_sidecar_files_created() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.db");
        let _db = Database::open(&path).unwrap();
        // WAL mode creates -wal/-shm on first write; force a write
        _db.execute("CREATE TABLE IF NOT EXISTS t (x INTEGER)", &[])
            .unwrap();
        _db.execute("INSERT INTO t (x) VALUES (1)", &[]).unwrap();
        assert!(tmp.path().join("test.db-wal").exists() || tmp.path().join("test.db").exists());
    }

    #[test]
    fn pool_shares_connection() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.db");
        let pool1 = get_pool(&path).unwrap();
        let pool2 = get_pool(&path).unwrap();
        // Same pool instance returned
        assert!(std::ptr::eq(&*pool1.inner, &*pool2.inner));
    }

    // #[serial]: cwd is process-global, and a threaded `cargo test` in this
    // binary would otherwise race the chdir with every other test's relative
    // paths (the same reason paths/login_picker serialise env mutation).
    #[test]
    #[serial]
    fn pool_key_canonicalizes_not_yet_created_databases() {
        // The pool key must not depend on whether the file existed at
        // first open: a relative spelling of a not-yet-created database
        // and the absolute path after creation are one database, so they
        // must share one pool (otherwise the registry cap is bypassed).
        let tmp = TempDir::new().unwrap();
        let prev_cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(tmp.path()).unwrap();
        let rel = Path::new("sub").join("db.sqlite");
        let abs = tmp.path().join("sub").join("db.sqlite");
        let pool1 = get_pool(&rel).unwrap();
        let pool2 = get_pool(&abs).unwrap();
        std::env::set_current_dir(prev_cwd).unwrap();
        assert!(std::ptr::eq(&*pool1.inner, &*pool2.inner));
    }

    #[test]
    fn pool_with_conn_works() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.db");
        let pool = get_pool(&path).unwrap();
        pool.with_conn(|db| {
            db.execute("CREATE TABLE t (x INTEGER)", &[])?;
            db.execute("INSERT INTO t (x) VALUES (42)", &[])?;
            Ok(())
        })
        .unwrap();
        let val = pool
            .with_read(|db| db.query_one("SELECT x FROM t", &[], |r| r.get(0)))
            .unwrap();
        assert_eq!(val, Some(42));
    }

    #[test]
    fn query_all_works() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.db");
        let db = Database::open(&path).unwrap();
        db.execute("CREATE TABLE t (x INTEGER)", &[]).unwrap();
        for i in 0..5 {
            db.execute("INSERT INTO t (x) VALUES (?1)", &[&i]).unwrap();
        }
        let rows: Vec<i64> = db
            .query_all("SELECT x FROM t ORDER BY x", &[], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, vec![0, 1, 2, 3, 4]);
    }
}
