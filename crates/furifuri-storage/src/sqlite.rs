//! SQLite + WAL implementation of [`furifuri_core::ConversationStore`].
//!
//! Uses a dedicated single writer thread communicating over synchronous channels so write
//! transactions never block async runtime workers and avoid multi-writer lock contention,
//! paired with a bounded pool of read-only connections for concurrent WAL reads.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread::{self, JoinHandle};

use furifuri_core::{
    BlobRefRecord, CancelCheck, ConversationItem, ConversationRecord, ConversationStore,
    ConversationSummary, CrashRecoveryReport, DEFAULT_MEMORY_CATEGORY, InterruptReason,
    InterruptedTurnInfo, ItemContent, ItemKind, ItemRole, MAX_MEMORY_CATEGORY_CHARS,
    MAX_MEMORY_CONTENT_CHARS, MAX_MEMORY_KEY_CHARS, MemoryRecord, MemoryStore, StorageError,
    TurnFailureKind, TurnRecord, TurnStatus, TurnStatusUpdate, UsageStats,
    close_interrupted_turn_from_items, is_bidi_control,
};
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, config::DbConfig,
    params,
};

/// Current SQLite schema version tracked via `PRAGMA user_version`.
pub const CURRENT_SCHEMA_VERSION: u32 = 2;

/// Maximum number of long-term memory records stored in SQLite.
pub const MAX_MEMORIES: usize = 200;

static MEMORY_ID_NONCE: AtomicU64 = AtomicU64::new(1);

const BUSY_TIMEOUT_MS: u32 = 5_000;
const MAX_IDLE_READERS: usize = 8;

/// SQLite-backed [`ConversationStore`] with WAL mode, dedicated single writer thread,
/// concurrent read-only connections, and atomic transactional crash recovery.
pub struct SqliteConversationStore {
    mode: StoreMode,
    writer: Mutex<Option<WriterHandle>>,
    read_pool: Mutex<Vec<Connection>>,
    closed: AtomicBool,
}

#[derive(Debug, Clone)]
enum StoreMode {
    File(PathBuf),
    InMemory,
}

struct WriterHandle {
    tx: mpsc::Sender<WriteCommand>,
    join: JoinHandle<()>,
}

type Reply<T> = mpsc::Sender<Result<T, StorageError>>;

enum WriteCommand {
    CreateConversation {
        id: String,
        title: String,
        now_ms: u64,
        reply: Reply<ConversationSummary>,
    },
    RenameConversation {
        conversation_id: String,
        title: String,
        now_ms: u64,
        reply: Reply<ConversationSummary>,
    },
    SetConversationArchived {
        conversation_id: String,
        archived: bool,
        now_ms: u64,
        reply: Reply<ConversationSummary>,
    },
    DeleteConversation {
        conversation_id: String,
        reply: Reply<bool>,
    },
    StartTurn {
        turn: TurnRecord,
        reply: Reply<()>,
    },
    UpdateTurnStatus {
        turn_id: String,
        update: TurnStatusUpdate,
        reply: Reply<()>,
    },
    AppendItems {
        items: Vec<ConversationItem>,
        reply: Reply<()>,
    },
    AddBlobRefs {
        refs: Vec<BlobRefRecord>,
        reply: Reply<()>,
    },
    CompleteInterruptedTurn {
        turn_id: String,
        synthetic_items: Vec<ConversationItem>,
        update: TurnStatusUpdate,
        reply: Reply<()>,
    },
    RecoverInFlightTurns {
        now_ms: u64,
        reply: Reply<CrashRecoveryReport>,
    },
    UpsertMemory {
        key: String,
        content: String,
        category: String,
        tainted: bool,
        now_ms: u64,
        cancel: Option<CancelCheck>,
        reply: Reply<MemoryRecord>,
    },
    UpdateMemory {
        id: String,
        key: String,
        content: String,
        category: String,
        tainted: bool,
        now_ms: u64,
        reply: Reply<MemoryRecord>,
    },
    DeleteMemory {
        id_or_key: String,
        cancel: Option<CancelCheck>,
        reply: Reply<bool>,
    },
    ClearMemories {
        reply: Reply<u64>,
    },
    #[cfg(test)]
    TestBarrier {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    },
    /// Read commands used only in `StoreMode::InMemory`, where the single in-memory
    /// connection lives exclusively on the writer thread.
    ReadListMemories {
        reply: Reply<Vec<MemoryRecord>>,
    },
    ReadGetMemory {
        id_or_key: String,
        reply: Reply<Option<MemoryRecord>>,
    },
    ReadListConversations {
        include_archived: bool,
        reply: Reply<Vec<ConversationSummary>>,
    },
    ReadGetConversation {
        conversation_id: String,
        reply: Reply<Option<ConversationRecord>>,
    },
    ReadGetTurn {
        turn_id: String,
        reply: Reply<Option<TurnRecord>>,
    },
    ReadListTurns {
        conversation_id: String,
        reply: Reply<Vec<TurnRecord>>,
    },
    ReadListItems {
        conversation_id: String,
        reply: Reply<Vec<ConversationItem>>,
    },
    ReadListTurnItems {
        turn_id: String,
        reply: Reply<Vec<ConversationItem>>,
    },
    ReadReferencedBlobIds {
        reply: Reply<HashSet<String>>,
    },
    ReadSchemaVersion {
        reply: Reply<u32>,
    },
    ReadJournalMode {
        reply: Reply<String>,
    },
    Shutdown {
        reply: Reply<()>,
    },
}

struct PooledReader<'a> {
    store: &'a SqliteConversationStore,
    conn: Option<Connection>,
}

impl<'a> PooledReader<'a> {
    fn conn(&self) -> &Connection {
        self.conn
            .as_ref()
            .expect("pooled reader connection must be present while borrowed")
    }
}

impl Drop for PooledReader<'_> {
    fn drop(&mut self) {
        // Never return a connection with an open transaction to the pool, or it would pin a
        // WAL read snapshot and block future checkpoints.
        if let Some(conn) = self.conn.take()
            && conn.is_autocommit()
            && !self.store.closed.load(Ordering::Acquire)
            && let Ok(mut pool) = self.store.read_pool.lock()
            && pool.len() < MAX_IDLE_READERS
        {
            pool.push(conn);
        }
    }
}

impl std::fmt::Debug for SqliteConversationStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteConversationStore")
            .field("mode", &self.mode)
            .field("closed", &self.closed.load(Ordering::Acquire))
            .finish()
    }
}

impl SqliteConversationStore {
    /// Opens (or creates) a SQLite conversation store at `path` in WAL mode.
    ///
    /// Parent directories are created automatically if missing. Never hardcodes any
    /// application data directory; callers inject `${dataDir}/furifuri.db`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| {
                StorageError::Backend(format!(
                    "failed to create sqlite parent directory `{}`: {err}",
                    parent.display()
                ))
            })?;
        }
        Self::spawn(StoreMode::File(path))
    }

    /// Opens an isolated in-memory SQLite conversation store for unit and integration tests.
    pub fn open_in_memory() -> Result<Self, StorageError> {
        Self::spawn(StoreMode::InMemory)
    }

    fn spawn(mode: StoreMode) -> Result<Self, StorageError> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<WriteCommand>();
        let (init_tx, init_rx) = mpsc::channel::<Result<(), StorageError>>();
        let thread_mode = mode.clone();

        let join = thread::Builder::new()
            .name("furifuri-sqlite-writer".to_owned())
            .spawn(move || {
                let conn = match open_writer_connection(&thread_mode) {
                    Ok(conn) => {
                        let _ = init_tx.send(Ok(()));
                        conn
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                writer_loop(conn, cmd_rx);
            })
            .map_err(|err| {
                StorageError::Backend(format!("failed to spawn sqlite writer thread: {err}"))
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                mode,
                writer: Mutex::new(Some(WriterHandle { tx: cmd_tx, join })),
                read_pool: Mutex::new(Vec::new()),
                closed: AtomicBool::new(false),
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                let _ = join.join();
                Err(StorageError::Backend(
                    "sqlite writer thread terminated during initialization".to_owned(),
                ))
            }
        }
    }

    /// Returns the active `PRAGMA user_version` of the database.
    pub fn schema_version(&self) -> Result<u32, StorageError> {
        match &self.mode {
            StoreMode::File(_) => {
                let reader = self.checkout_reader()?;
                query_schema_version(reader.conn())
            }
            StoreMode::InMemory => self.send_write(|reply| WriteCommand::ReadSchemaVersion { reply }),
        }
    }

    /// Returns the active `PRAGMA journal_mode` of the database (e.g. `"wal"` for file-backed DBs).
    pub fn journal_mode(&self) -> Result<String, StorageError> {
        match &self.mode {
            StoreMode::File(_) => {
                let reader = self.checkout_reader()?;
                query_journal_mode(reader.conn())
            }
            StoreMode::InMemory => self.send_write(|reply| WriteCommand::ReadJournalMode { reply }),
        }
    }

    /// Convenience alias for [`ConversationStore::list_referenced_blob_ids`] suitable for
    /// passing directly into `BlobStore::gc_unreferenced`.
    pub fn referenced_blob_ids(&self) -> Result<HashSet<String>, StorageError> {
        self.list_referenced_blob_ids()
    }

    /// Convenience alias for [`ConversationStore::recover_in_flight_turns`].
    pub fn recover_incomplete_turns(
        &self,
        now_ms: u64,
    ) -> Result<CrashRecoveryReport, StorageError> {
        self.recover_in_flight_turns(now_ms)
    }

    /// Gracefully drains all queued writes, closes read and write connections (skipping
    /// exit-time WAL checkpoint via `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE` to stay within the
    /// NSH 150ms quit budget), and joins the dedicated writer thread.
    ///
    /// Returns [`StorageError::Backend`] if the writer thread exited prematurely or panicked;
    /// subsequent calls are idempotent no-ops returning `Ok(())`. Also invoked on [`Drop`].
    pub fn shutdown(&self) -> Result<(), StorageError> {
        self.closed.store(true, Ordering::Release);

        // Drain idle read-only connections first before shutting down the writer.
        if let Ok(mut pool) = self.read_pool.lock() {
            pool.clear();
        }

        let handle = {
            let mut guard = self
                .writer
                .lock()
                .map_err(|_| StorageError::Backend("sqlite writer mutex poisoned".to_owned()))?;
            guard.take()
        };

        let Some(handle) = handle else {
            return Ok(());
        };

        let (reply_tx, reply_rx) = mpsc::channel();
        let send_res = handle
            .tx
            .send(WriteCommand::Shutdown { reply: reply_tx });
        drop(handle.tx);

        let reply_result = match send_res {
            Ok(()) => reply_rx.recv().map_err(|_| {
                StorageError::Backend(
                    "sqlite writer thread terminated before acknowledging shutdown".to_owned(),
                )
            })?,
            Err(_) => Err(StorageError::Backend(
                "sqlite writer thread channel closed before shutdown".to_owned(),
            )),
        };

        let join_result = handle.join.join().map_err(|_| {
            StorageError::Backend("sqlite writer thread panicked during shutdown".to_owned())
        });

        reply_result.and(join_result)
    }

    fn send_write<T>(
        &self,
        build: impl FnOnce(Reply<T>) -> WriteCommand,
    ) -> Result<T, StorageError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(StorageError::Backend(
                "sqlite store has been shut down".to_owned(),
            ));
        }

        let (reply_tx, reply_rx) = mpsc::channel();
        {
            let guard = self
                .writer
                .lock()
                .map_err(|_| StorageError::Backend("sqlite writer mutex poisoned".to_owned()))?;
            let Some(handle) = guard.as_ref() else {
                return Err(StorageError::Backend(
                    "sqlite store has been shut down".to_owned(),
                ));
            };
            handle.tx.send(build(reply_tx)).map_err(|_| {
                StorageError::Backend("sqlite writer thread channel closed".to_owned())
            })?;
        }

        reply_rx.recv().map_err(|_| {
            StorageError::Backend("sqlite writer thread dropped reply channel".to_owned())
        })?
    }

    fn checkout_reader(&self) -> Result<PooledReader<'_>, StorageError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(StorageError::Backend(
                "sqlite store has been shut down".to_owned(),
            ));
        }

        let path = match &self.mode {
            StoreMode::File(path) => path,
            StoreMode::InMemory => {
                return Err(StorageError::Backend(
                    "read pool is not used for in-memory stores".to_owned(),
                ));
            }
        };

        let cached = {
            let mut pool = self
                .read_pool
                .lock()
                .map_err(|_| StorageError::Backend("sqlite read pool mutex poisoned".to_owned()))?;
            pool.pop()
        };

        let conn = match cached {
            Some(conn) => conn,
            None => open_reader_connection(path)?,
        };

        Ok(PooledReader {
            store: self,
            conn: Some(conn),
        })
    }
}

impl Drop for SqliteConversationStore {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

impl ConversationStore for SqliteConversationStore {
    fn create_conversation(
        &self,
        id: &str,
        title: &str,
        now_ms: u64,
    ) -> Result<ConversationSummary, StorageError> {
        if id.trim().is_empty() {
            return Err(StorageError::InvalidInput(
                "conversation id must not be empty".to_owned(),
            ));
        }
        self.send_write(|reply| WriteCommand::CreateConversation {
            id: id.to_owned(),
            title: title.to_owned(),
            now_ms,
            reply,
        })
    }

    fn list_conversations(
        &self,
        include_archived: bool,
    ) -> Result<Vec<ConversationSummary>, StorageError> {
        match &self.mode {
            StoreMode::File(_) => {
                let reader = self.checkout_reader()?;
                query_list_conversations(reader.conn(), include_archived)
            }
            StoreMode::InMemory => self.send_write(|reply| WriteCommand::ReadListConversations {
                include_archived,
                reply,
            }),
        }
    }

    fn get_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<ConversationRecord>, StorageError> {
        match &self.mode {
            StoreMode::File(_) => {
                let reader = self.checkout_reader()?;
                query_get_conversation(reader.conn(), conversation_id)
            }
            StoreMode::InMemory => self.send_write(|reply| WriteCommand::ReadGetConversation {
                conversation_id: conversation_id.to_owned(),
                reply,
            }),
        }
    }

    fn rename_conversation(
        &self,
        conversation_id: &str,
        title: &str,
        now_ms: u64,
    ) -> Result<ConversationSummary, StorageError> {
        self.send_write(|reply| WriteCommand::RenameConversation {
            conversation_id: conversation_id.to_owned(),
            title: title.to_owned(),
            now_ms,
            reply,
        })
    }

    fn set_conversation_archived(
        &self,
        conversation_id: &str,
        archived: bool,
        now_ms: u64,
    ) -> Result<ConversationSummary, StorageError> {
        self.send_write(|reply| WriteCommand::SetConversationArchived {
            conversation_id: conversation_id.to_owned(),
            archived,
            now_ms,
            reply,
        })
    }

    fn delete_conversation(&self, conversation_id: &str) -> Result<bool, StorageError> {
        self.send_write(|reply| WriteCommand::DeleteConversation {
            conversation_id: conversation_id.to_owned(),
            reply,
        })
    }

    fn start_turn(&self, turn: &TurnRecord) -> Result<(), StorageError> {
        if turn.id.trim().is_empty() {
            return Err(StorageError::InvalidInput(
                "turn id must not be empty".to_owned(),
            ));
        }
        self.send_write(|reply| WriteCommand::StartTurn {
            turn: turn.clone(),
            reply,
        })
    }

    fn update_turn_status(
        &self,
        turn_id: &str,
        update: &TurnStatusUpdate,
    ) -> Result<(), StorageError> {
        self.send_write(|reply| WriteCommand::UpdateTurnStatus {
            turn_id: turn_id.to_owned(),
            update: update.clone(),
            reply,
        })
    }

    fn get_turn(&self, turn_id: &str) -> Result<Option<TurnRecord>, StorageError> {
        match &self.mode {
            StoreMode::File(_) => {
                let reader = self.checkout_reader()?;
                query_get_turn(reader.conn(), turn_id)
            }
            StoreMode::InMemory => self.send_write(|reply| WriteCommand::ReadGetTurn {
                turn_id: turn_id.to_owned(),
                reply,
            }),
        }
    }

    fn list_turns(&self, conversation_id: &str) -> Result<Vec<TurnRecord>, StorageError> {
        match &self.mode {
            StoreMode::File(_) => {
                let reader = self.checkout_reader()?;
                query_list_turns(reader.conn(), conversation_id)
            }
            StoreMode::InMemory => self.send_write(|reply| WriteCommand::ReadListTurns {
                conversation_id: conversation_id.to_owned(),
                reply,
            }),
        }
    }

    fn append_item(&self, item: &ConversationItem) -> Result<(), StorageError> {
        self.append_items(std::slice::from_ref(item))
    }

    fn append_items(&self, items: &[ConversationItem]) -> Result<(), StorageError> {
        if items.is_empty() {
            return Ok(());
        }
        for item in items {
            if item.id.trim().is_empty() {
                return Err(StorageError::InvalidInput(
                    "conversation item id must not be empty".to_owned(),
                ));
            }
        }
        self.send_write(|reply| WriteCommand::AppendItems {
            items: items.to_vec(),
            reply,
        })
    }

    fn list_items(&self, conversation_id: &str) -> Result<Vec<ConversationItem>, StorageError> {
        match &self.mode {
            StoreMode::File(_) => {
                let reader = self.checkout_reader()?;
                query_list_items(reader.conn(), conversation_id)
            }
            StoreMode::InMemory => self.send_write(|reply| WriteCommand::ReadListItems {
                conversation_id: conversation_id.to_owned(),
                reply,
            }),
        }
    }

    fn list_turn_items(&self, turn_id: &str) -> Result<Vec<ConversationItem>, StorageError> {
        match &self.mode {
            StoreMode::File(_) => {
                let reader = self.checkout_reader()?;
                query_list_turn_items(reader.conn(), turn_id)
            }
            StoreMode::InMemory => self.send_write(|reply| WriteCommand::ReadListTurnItems {
                turn_id: turn_id.to_owned(),
                reply,
            }),
        }
    }

    fn add_blob_refs(&self, refs: &[BlobRefRecord]) -> Result<(), StorageError> {
        if refs.is_empty() {
            return Ok(());
        }
        self.send_write(|reply| WriteCommand::AddBlobRefs {
            refs: refs.to_vec(),
            reply,
        })
    }

    fn list_referenced_blob_ids(&self) -> Result<HashSet<String>, StorageError> {
        match &self.mode {
            StoreMode::File(_) => {
                let reader = self.checkout_reader()?;
                query_referenced_blob_ids(reader.conn())
            }
            StoreMode::InMemory => {
                self.send_write(|reply| WriteCommand::ReadReferencedBlobIds { reply })
            }
        }
    }

    fn complete_interrupted_turn(
        &self,
        turn_id: &str,
        synthetic_items: &[ConversationItem],
        update: &TurnStatusUpdate,
    ) -> Result<(), StorageError> {
        for item in synthetic_items {
            if item.id.trim().is_empty() {
                return Err(StorageError::InvalidInput(
                    "synthetic item id must not be empty".to_owned(),
                ));
            }
            if item.turn_id != turn_id {
                return Err(StorageError::InvalidInput(format!(
                    "synthetic item `{}` belongs to turn `{}` rather than `{turn_id}`",
                    item.id, item.turn_id
                )));
            }
        }
        self.send_write(|reply| WriteCommand::CompleteInterruptedTurn {
            turn_id: turn_id.to_owned(),
            synthetic_items: synthetic_items.to_vec(),
            update: update.clone(),
            reply,
        })
    }

    fn recover_in_flight_turns(&self, now_ms: u64) -> Result<CrashRecoveryReport, StorageError> {
        self.send_write(|reply| WriteCommand::RecoverInFlightTurns { now_ms, reply })
    }
}

impl MemoryStore for SqliteConversationStore {
    fn list_memories(&self) -> Result<Vec<MemoryRecord>, StorageError> {
        match &self.mode {
            StoreMode::File(_) => {
                let reader = self.checkout_reader()?;
                query_list_memories(reader.conn())
            }
            StoreMode::InMemory => self.send_write(|reply| WriteCommand::ReadListMemories { reply }),
        }
    }

    fn get_memory(&self, id_or_key: &str) -> Result<Option<MemoryRecord>, StorageError> {
        let trimmed = id_or_key.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        match &self.mode {
            StoreMode::File(_) => {
                let reader = self.checkout_reader()?;
                query_get_memory(reader.conn(), trimmed)
            }
            StoreMode::InMemory => self.send_write(|reply| WriteCommand::ReadGetMemory {
                id_or_key: trimmed.to_owned(),
                reply,
            }),
        }
    }

    fn upsert_memory(
        &self,
        key: &str,
        content: &str,
        category: &str,
        tainted: bool,
        now_ms: u64,
    ) -> Result<MemoryRecord, StorageError> {
        let (clean_key, _key_norm, clean_content, clean_category) =
            validate_and_clean_memory_fields(key, content, category)?;
        self.send_write(|reply| WriteCommand::UpsertMemory {
            key: clean_key,
            content: clean_content,
            category: clean_category,
            tainted,
            now_ms,
            cancel: None,
            reply,
        })
    }

    fn upsert_memory_cancellable(
        &self,
        key: &str,
        content: &str,
        category: &str,
        tainted: bool,
        now_ms: u64,
        is_cancelled: CancelCheck,
    ) -> Result<MemoryRecord, StorageError> {
        if is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        let (clean_key, _key_norm, clean_content, clean_category) =
            validate_and_clean_memory_fields(key, content, category)?;
        self.send_write(|reply| WriteCommand::UpsertMemory {
            key: clean_key,
            content: clean_content,
            category: clean_category,
            tainted,
            now_ms,
            cancel: Some(is_cancelled),
            reply,
        })
    }

    fn update_memory(
        &self,
        id: &str,
        key: &str,
        content: &str,
        category: &str,
        tainted: bool,
        now_ms: u64,
    ) -> Result<MemoryRecord, StorageError> {
        let trimmed_id = id.trim();
        if trimmed_id.is_empty() {
            return Err(StorageError::InvalidInput(
                "memory id must not be empty".to_owned(),
            ));
        }
        let (clean_key, _key_norm, clean_content, clean_category) =
            validate_and_clean_memory_fields(key, content, category)?;
        self.send_write(|reply| WriteCommand::UpdateMemory {
            id: trimmed_id.to_owned(),
            key: clean_key,
            content: clean_content,
            category: clean_category,
            tainted,
            now_ms,
            reply,
        })
    }

    fn delete_memory(&self, id_or_key: &str) -> Result<bool, StorageError> {
        let trimmed = id_or_key.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        self.send_write(|reply| WriteCommand::DeleteMemory {
            id_or_key: trimmed.to_owned(),
            cancel: None,
            reply,
        })
    }

    fn delete_memory_cancellable(
        &self,
        id_or_key: &str,
        is_cancelled: CancelCheck,
    ) -> Result<bool, StorageError> {
        if is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        let trimmed = id_or_key.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        self.send_write(|reply| WriteCommand::DeleteMemory {
            id_or_key: trimmed.to_owned(),
            cancel: Some(is_cancelled),
            reply,
        })
    }

    fn clear_memories(&self) -> Result<u64, StorageError> {
        self.send_write(|reply| WriteCommand::ClearMemories { reply })
    }
}

fn open_writer_connection(mode: &StoreMode) -> Result<Connection, StorageError> {
    let is_file_backed = matches!(mode, StoreMode::File(_));
    let mut conn = match mode {
        StoreMode::File(path) => Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(map_sqlite_err)?,
        StoreMode::InMemory => Connection::open_in_memory().map_err(map_sqlite_err)?,
    };

    if is_file_backed {
        // Avoid exit-time synchronous checkpoint / Windows winDelete retry spikes;
        // WAL is reclaimed on next startup below (and via default wal_autocheckpoint=1000).
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .map_err(map_sqlite_err)?;
    }

    configure_writer_pragmas(&conn, is_file_backed)?;
    migrate_schema(&mut conn)?;

    if is_file_backed {
        // Reclaim any WAL frames left by a previous `NO_CKPT_ON_CLOSE` exit off the quit path.
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
    Ok(conn)
}

fn open_reader_connection(path: &Path) -> Result<Connection, StorageError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(map_sqlite_err)?;

    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(map_sqlite_err)?;

    conn.execute_batch(&format!(
        "PRAGMA busy_timeout = {BUSY_TIMEOUT_MS};
         PRAGMA foreign_keys = ON;
         PRAGMA query_only = ON;"
    ))
    .map_err(map_sqlite_err)?;
    Ok(conn)
}

fn configure_writer_pragmas(conn: &Connection, is_file_backed: bool) -> Result<(), StorageError> {
    // Configure busy_timeout BEFORE switching journal_mode to WAL so concurrent startup
    // connections wait cleanly instead of failing immediately with SQLITE_BUSY.
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout = {BUSY_TIMEOUT_MS};
         PRAGMA foreign_keys = ON;"
    ))
    .map_err(map_sqlite_err)?;

    if is_file_backed {
        let mut actual_mode: Option<String> = None;
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| {
            actual_mode = Some(row.get::<_, String>(0)?);
            Ok(())
        })
        .map_err(map_sqlite_err)?;

        let observed = actual_mode.unwrap_or_default();
        if !observed.eq_ignore_ascii_case("wal") {
            return Err(StorageError::Backend(format!(
                "failed to enable SQLite WAL journal mode: expected `wal`, got `{observed}`"
            )));
        }
    }

    conn.execute_batch("PRAGMA synchronous = NORMAL;")
        .map_err(map_sqlite_err)
}

fn migrate_schema(conn: &mut Connection) -> Result<(), StorageError> {
    let mut version = query_schema_version(conn)?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(StorageError::Backend(format!(
            "database schema version {version} is newer than supported version {CURRENT_SCHEMA_VERSION}"
        )));
    }
    if version < 1 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite_err)?;
        tx.execute_batch(SCHEMA_V1_SQL).map_err(map_sqlite_err)?;
        tx.pragma_update(None, "user_version", 1u32)
            .map_err(map_sqlite_err)?;
        tx.commit().map_err(map_sqlite_err)?;
        version = 1;
    }
    if version < 2 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite_err)?;
        tx.execute_batch(SCHEMA_V2_SQL).map_err(map_sqlite_err)?;
        tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)
            .map_err(map_sqlite_err)?;
        tx.commit().map_err(map_sqlite_err)?;
    }
    Ok(())
}

const SCHEMA_V1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS conversations (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL,
    archived INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_conversations_updated_at
    ON conversations (archived, updated_at_ms DESC, id ASC);

CREATE TABLE IF NOT EXISTS turns (
    id TEXT PRIMARY KEY NOT NULL,
    conversation_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    status TEXT NOT NULL,
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    interrupted_json TEXT,
    usage_json TEXT,
    failure_kind_json TEXT,
    failure_message TEXT,
    FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE,
    UNIQUE (conversation_id, ord)
);

CREATE INDEX IF NOT EXISTS idx_turns_conversation_ord
    ON turns (conversation_id, ord ASC, id ASC);

CREATE INDEX IF NOT EXISTS idx_turns_status
    ON turns (status);

CREATE TABLE IF NOT EXISTS items (
    id TEXT PRIMARY KEY NOT NULL,
    turn_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    role TEXT NOT NULL,
    kind TEXT NOT NULL,
    content_json TEXT NOT NULL,
    provider_raw_json TEXT,
    thought_signature TEXT,
    created_at_ms INTEGER NOT NULL,
    FOREIGN KEY (turn_id) REFERENCES turns(id) ON DELETE CASCADE,
    UNIQUE (turn_id, ord)
);

CREATE INDEX IF NOT EXISTS idx_items_turn_ord
    ON items (turn_id, ord ASC, id ASC);

CREATE TABLE IF NOT EXISTS blob_refs (
    blob_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    item_id TEXT,
    created_at_ms INTEGER NOT NULL,
    FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE,
    FOREIGN KEY (turn_id) REFERENCES turns(id) ON DELETE CASCADE,
    FOREIGN KEY (item_id) REFERENCES items(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_blob_refs_blob_id
    ON blob_refs (blob_id);

CREATE INDEX IF NOT EXISTS idx_blob_refs_conversation_id
    ON blob_refs (conversation_id);

CREATE INDEX IF NOT EXISTS idx_blob_refs_turn_id
    ON blob_refs (turn_id);

CREATE INDEX IF NOT EXISTS idx_blob_refs_item_id
    ON blob_refs (item_id);

CREATE UNIQUE INDEX IF NOT EXISTS idx_blob_refs_unique
    ON blob_refs (blob_id, conversation_id, turn_id, COALESCE(item_id, ''));
"#;

const SCHEMA_V2_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS memories (
    id TEXT PRIMARY KEY NOT NULL,
    mem_key TEXT NOT NULL,
    mem_key_norm TEXT NOT NULL UNIQUE,
    content TEXT NOT NULL,
    category TEXT NOT NULL,
    tainted INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_memories_updated_at
    ON memories (updated_at_ms DESC, id ASC);
"#;

fn writer_loop(mut conn: Connection, rx: mpsc::Receiver<WriteCommand>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WriteCommand::CreateConversation {
                id,
                title,
                now_ms,
                reply,
            } => {
                let _ = reply.send(exec_create_conversation(&mut conn, &id, &title, now_ms));
            }
            WriteCommand::RenameConversation {
                conversation_id,
                title,
                now_ms,
                reply,
            } => {
                let _ = reply.send(exec_rename_conversation(
                    &mut conn,
                    &conversation_id,
                    &title,
                    now_ms,
                ));
            }
            WriteCommand::SetConversationArchived {
                conversation_id,
                archived,
                now_ms,
                reply,
            } => {
                let _ = reply.send(exec_set_conversation_archived(
                    &mut conn,
                    &conversation_id,
                    archived,
                    now_ms,
                ));
            }
            WriteCommand::DeleteConversation {
                conversation_id,
                reply,
            } => {
                let _ = reply.send(exec_delete_conversation(&mut conn, &conversation_id));
            }
            WriteCommand::StartTurn { turn, reply } => {
                let _ = reply.send(exec_start_turn(&mut conn, &turn));
            }
            WriteCommand::UpdateTurnStatus {
                turn_id,
                update,
                reply,
            } => {
                let _ = reply.send(exec_update_turn_status(&mut conn, &turn_id, &update));
            }
            WriteCommand::AppendItems { items, reply } => {
                let _ = reply.send(exec_append_items(&mut conn, &items));
            }
            WriteCommand::AddBlobRefs { refs, reply } => {
                let _ = reply.send(exec_add_blob_refs(&mut conn, &refs));
            }
            WriteCommand::CompleteInterruptedTurn {
                turn_id,
                synthetic_items,
                update,
                reply,
            } => {
                let _ = reply.send(exec_complete_interrupted_turn(
                    &mut conn,
                    &turn_id,
                    &synthetic_items,
                    &update,
                ));
            }
            WriteCommand::RecoverInFlightTurns { now_ms, reply } => {
                let _ = reply.send(exec_recover_in_flight_turns(&mut conn, now_ms));
            }
            WriteCommand::UpsertMemory {
                key,
                content,
                category,
                tainted,
                now_ms,
                cancel,
                reply,
            } => {
                if is_cancelled(cancel.as_ref()) {
                    let _ = reply.send(Err(StorageError::Cancelled));
                } else {
                    let _ = reply.send(exec_upsert_memory(
                        &mut conn,
                        &key,
                        &content,
                        &category,
                        tainted,
                        now_ms,
                        cancel.as_ref(),
                    ));
                }
            }
            WriteCommand::UpdateMemory {
                id,
                key,
                content,
                category,
                tainted,
                now_ms,
                reply,
            } => {
                let _ = reply.send(exec_update_memory(
                    &mut conn, &id, &key, &content, &category, tainted, now_ms,
                ));
            }
            WriteCommand::DeleteMemory {
                id_or_key,
                cancel,
                reply,
            } => {
                if is_cancelled(cancel.as_ref()) {
                    let _ = reply.send(Err(StorageError::Cancelled));
                } else {
                    let _ = reply.send(exec_delete_memory(
                        &mut conn,
                        &id_or_key,
                        cancel.as_ref(),
                    ));
                }
            }
            WriteCommand::ClearMemories { reply } => {
                let _ = reply.send(exec_clear_memories(&mut conn));
            }
            #[cfg(test)]
            WriteCommand::TestBarrier { entered, release } => {
                let _ = entered.send(());
                let _ = release.recv();
            }
            WriteCommand::ReadListMemories { reply } => {
                let _ = reply.send(query_list_memories(&conn));
            }
            WriteCommand::ReadGetMemory { id_or_key, reply } => {
                let _ = reply.send(query_get_memory(&conn, &id_or_key));
            }
            WriteCommand::ReadListConversations {
                include_archived,
                reply,
            } => {
                let _ = reply.send(query_list_conversations(&conn, include_archived));
            }
            WriteCommand::ReadGetConversation {
                conversation_id,
                reply,
            } => {
                let _ = reply.send(query_get_conversation(&conn, &conversation_id));
            }
            WriteCommand::ReadGetTurn { turn_id, reply } => {
                let _ = reply.send(query_get_turn(&conn, &turn_id));
            }
            WriteCommand::ReadListTurns {
                conversation_id,
                reply,
            } => {
                let _ = reply.send(query_list_turns(&conn, &conversation_id));
            }
            WriteCommand::ReadListItems {
                conversation_id,
                reply,
            } => {
                let _ = reply.send(query_list_items(&conn, &conversation_id));
            }
            WriteCommand::ReadListTurnItems { turn_id, reply } => {
                let _ = reply.send(query_list_turn_items(&conn, &turn_id));
            }
            WriteCommand::ReadReferencedBlobIds { reply } => {
                let _ = reply.send(query_referenced_blob_ids(&conn));
            }
            WriteCommand::ReadSchemaVersion { reply } => {
                let _ = reply.send(query_schema_version(&conn));
            }
            WriteCommand::ReadJournalMode { reply } => {
                let _ = reply.send(query_journal_mode(&conn));
            }
            WriteCommand::Shutdown { reply } => {
                let close_res = conn
                    .close()
                    .map_err(|(_, err)| map_sqlite_err(err));
                let _ = reply.send(close_res);
                return;
            }
        }
    }

    let _ = conn.close();
}

fn exec_create_conversation(
    conn: &mut Connection,
    id: &str,
    title: &str,
    now_ms: u64,
) -> Result<ConversationSummary, StorageError> {
    let ts = u64_to_i64(now_ms, "now_ms")?;
    conn.execute(
        "INSERT INTO conversations (id, title, archived, created_at_ms, updated_at_ms)
         VALUES (?1, ?2, 0, ?3, ?3)",
        params![id, title, ts],
    )
    .map_err(map_sqlite_err)?;

    Ok(ConversationSummary {
        id: id.to_owned(),
        title: title.to_owned(),
        archived: false,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
        turn_count: 0,
        preview_text: None,
    })
}

fn exec_rename_conversation(
    conn: &mut Connection,
    conversation_id: &str,
    title: &str,
    now_ms: u64,
) -> Result<ConversationSummary, StorageError> {
    let ts = u64_to_i64(now_ms, "now_ms")?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite_err)?;
    let changed = tx
        .execute(
            "UPDATE conversations
             SET title = ?2, updated_at_ms = MAX(updated_at_ms, ?3)
             WHERE id = ?1",
            params![conversation_id, title, ts],
        )
        .map_err(map_sqlite_err)?;
    if changed == 0 {
        return Err(StorageError::NotFound(format!(
            "conversation `{conversation_id}`"
        )));
    }
    let summary = query_conversation_summary(&tx, conversation_id)?
        .ok_or_else(|| StorageError::NotFound(format!("conversation `{conversation_id}`")))?;
    tx.commit().map_err(map_sqlite_err)?;
    Ok(summary)
}

fn exec_set_conversation_archived(
    conn: &mut Connection,
    conversation_id: &str,
    archived: bool,
    now_ms: u64,
) -> Result<ConversationSummary, StorageError> {
    let ts = u64_to_i64(now_ms, "now_ms")?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite_err)?;
    let changed = tx
        .execute(
            "UPDATE conversations
             SET archived = ?2, updated_at_ms = MAX(updated_at_ms, ?3)
             WHERE id = ?1",
            params![conversation_id, i64::from(archived), ts],
        )
        .map_err(map_sqlite_err)?;
    if changed == 0 {
        return Err(StorageError::NotFound(format!(
            "conversation `{conversation_id}`"
        )));
    }
    let summary = query_conversation_summary(&tx, conversation_id)?
        .ok_or_else(|| StorageError::NotFound(format!("conversation `{conversation_id}`")))?;
    tx.commit().map_err(map_sqlite_err)?;
    Ok(summary)
}

fn exec_delete_conversation(
    conn: &mut Connection,
    conversation_id: &str,
) -> Result<bool, StorageError> {
    let changed = conn
        .execute(
            "DELETE FROM conversations WHERE id = ?1",
            params![conversation_id],
        )
        .map_err(map_sqlite_err)?;
    Ok(changed > 0)
}

fn exec_start_turn(conn: &mut Connection, turn: &TurnRecord) -> Result<(), StorageError> {
    let ord = u64_to_i64(turn.ord, "turn.ord")?;
    let started_at_ms = u64_to_i64(turn.started_at_ms, "turn.started_at_ms")?;
    let finished_at_ms = turn
        .finished_at_ms
        .map(|v| u64_to_i64(v, "turn.finished_at_ms"))
        .transpose()?;
    let interrupted_json = serialize_opt_json(&turn.interrupted)?;
    let usage_json = serialize_opt_json(&turn.usage)?;
    let failure_kind_json = serialize_opt_json(&turn.failure_kind)?;

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite_err)?;
    tx.execute(
        "INSERT INTO turns (
            id, conversation_id, ord, status, started_at_ms, finished_at_ms,
            interrupted_json, usage_json, failure_kind_json, failure_message
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            &turn.id,
            &turn.conversation_id,
            ord,
            turn.status.as_str(),
            started_at_ms,
            finished_at_ms,
            interrupted_json,
            usage_json,
            failure_kind_json,
            &turn.failure_message,
        ],
    )
    .map_err(map_sqlite_err)?;

    let touch_ts = finished_at_ms.map_or(started_at_ms, |f| started_at_ms.max(f));
    tx.execute(
        "UPDATE conversations
         SET updated_at_ms = MAX(updated_at_ms, ?2)
         WHERE id = ?1",
        params![&turn.conversation_id, touch_ts],
    )
    .map_err(map_sqlite_err)?;

    tx.commit().map_err(map_sqlite_err)
}

fn exec_update_turn_status(
    conn: &mut Connection,
    turn_id: &str,
    update: &TurnStatusUpdate,
) -> Result<(), StorageError> {
    let finished_at_ms = update
        .finished_at_ms
        .map(|v| u64_to_i64(v, "update.finished_at_ms"))
        .transpose()?;
    let interrupted_json = serialize_opt_json(&update.interrupted)?;
    let usage_json = serialize_opt_json(&update.usage)?;
    let failure_kind_json = serialize_opt_json(&update.failure_kind)?;

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite_err)?;

    let conversation_id: Option<String> = tx
        .query_row(
            "SELECT conversation_id FROM turns WHERE id = ?1",
            params![turn_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sqlite_err)?;
    let Some(conversation_id) = conversation_id else {
        return Err(StorageError::NotFound(format!("turn `{turn_id}`")));
    };

    tx.execute(
        "UPDATE turns
         SET status = ?2,
             finished_at_ms = ?3,
             interrupted_json = ?4,
             usage_json = ?5,
             failure_kind_json = ?6,
             failure_message = ?7
         WHERE id = ?1",
        params![
            turn_id,
            update.status.as_str(),
            finished_at_ms,
            interrupted_json,
            usage_json,
            failure_kind_json,
            &update.failure_message,
        ],
    )
    .map_err(map_sqlite_err)?;

    if let Some(ts) = finished_at_ms {
        tx.execute(
            "UPDATE conversations
             SET updated_at_ms = MAX(updated_at_ms, ?2)
             WHERE id = ?1",
            params![&conversation_id, ts],
        )
        .map_err(map_sqlite_err)?;
    }

    tx.commit().map_err(map_sqlite_err)
}

fn exec_append_items(
    conn: &mut Connection,
    items: &[ConversationItem],
) -> Result<(), StorageError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite_err)?;
    insert_items_in_tx(&tx, items)?;
    tx.commit().map_err(map_sqlite_err)
}

fn insert_items_in_tx(
    tx: &rusqlite::Transaction<'_>,
    items: &[ConversationItem],
) -> Result<(), StorageError> {
    for item in items {
        let ord = u64_to_i64(item.ord, "item.ord")?;
        let created_at_ms = u64_to_i64(item.created_at_ms, "item.created_at_ms")?;

        let conversation_id: Option<String> = tx
            .query_row(
                "SELECT conversation_id FROM turns WHERE id = ?1",
                params![&item.turn_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite_err)?;
        let Some(conversation_id) = conversation_id else {
            return Err(StorageError::NotFound(format!("turn `{}`", item.turn_id)));
        };

        let blob_ids = extract_item_blob_ids(item)?;

        tx.execute(
            "INSERT INTO items (
                id, turn_id, ord, role, kind, content_json,
                provider_raw_json, thought_signature, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                &item.id,
                &item.turn_id,
                ord,
                item.role.as_str(),
                item.kind.as_str(),
                &item.content_json,
                &item.provider_raw_json,
                &item.thought_signature,
                created_at_ms,
            ],
        )
        .map_err(map_sqlite_err)?;

        for blob_id in blob_ids {
            tx.execute(
                "INSERT OR IGNORE INTO blob_refs (
                    blob_id, conversation_id, turn_id, item_id, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![blob_id, &conversation_id, &item.turn_id, &item.id, created_at_ms],
            )
            .map_err(map_sqlite_err)?;
        }

        tx.execute(
            "UPDATE conversations
             SET updated_at_ms = MAX(updated_at_ms, ?2)
             WHERE id = ?1",
            params![&conversation_id, created_at_ms],
        )
        .map_err(map_sqlite_err)?;
    }
    Ok(())
}

fn extract_item_blob_ids(item: &ConversationItem) -> Result<Vec<String>, StorageError> {
    let decoded = item.decode_content().map_err(|err| {
        StorageError::Serialization(format!(
            "failed to decode item `{}` content_json: {err}",
            item.id
        ))
    })?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push_id = |raw: String| {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            out.push(trimmed.to_owned());
        }
    };
    match decoded {
        ItemContent::ImageRef { blob_id, .. } => push_id(blob_id),
        ItemContent::AudioTranscript { blob_id, .. } => {
            if let Some(id) = blob_id {
                push_id(id);
            }
        }
        ItemContent::FunctionResponse { attachments, .. } => {
            for att in attachments {
                push_id(att.blob_id);
            }
        }
        ItemContent::Text { .. }
        | ItemContent::Thought { .. }
        | ItemContent::FunctionCall { .. }
        | ItemContent::ApprovalRequest { .. }
        | ItemContent::ApprovalDecision { .. }
        | ItemContent::ErrorNotice { .. }
        | ItemContent::SystemNotice { .. } => {}
    }
    Ok(out)
}

fn exec_add_blob_refs(conn: &mut Connection, refs: &[BlobRefRecord]) -> Result<(), StorageError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite_err)?;
    for record in refs {
        if record.blob_id.trim().is_empty() {
            return Err(StorageError::InvalidInput(
                "blob_id must not be empty".to_owned(),
            ));
        }
        let created_at_ms = u64_to_i64(record.created_at_ms, "blob_ref.created_at_ms")?;
        tx.execute(
            "INSERT OR IGNORE INTO blob_refs (
                blob_id, conversation_id, turn_id, item_id, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                &record.blob_id,
                &record.conversation_id,
                &record.turn_id,
                &record.item_id,
                created_at_ms,
            ],
        )
        .map_err(map_sqlite_err)?;
    }
    tx.commit().map_err(map_sqlite_err)
}

fn exec_complete_interrupted_turn(
    conn: &mut Connection,
    turn_id: &str,
    synthetic_items: &[ConversationItem],
    update: &TurnStatusUpdate,
) -> Result<(), StorageError> {
    let finished_at_ms = update
        .finished_at_ms
        .map(|v| u64_to_i64(v, "update.finished_at_ms"))
        .transpose()?;
    let interrupted_json = serialize_opt_json(&update.interrupted)?;
    let usage_json = serialize_opt_json(&update.usage)?;
    let failure_kind_json = serialize_opt_json(&update.failure_kind)?;

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite_err)?;

    let conversation_id: Option<String> = tx
        .query_row(
            "SELECT conversation_id FROM turns WHERE id = ?1",
            params![turn_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sqlite_err)?;
    let Some(conversation_id) = conversation_id else {
        return Err(StorageError::NotFound(format!("turn `{turn_id}`")));
    };

    insert_items_in_tx(&tx, synthetic_items)?;

    tx.execute(
        "UPDATE turns
         SET status = ?2,
             finished_at_ms = ?3,
             interrupted_json = ?4,
             usage_json = ?5,
             failure_kind_json = ?6,
             failure_message = ?7
         WHERE id = ?1",
        params![
            turn_id,
            update.status.as_str(),
            finished_at_ms,
            interrupted_json,
            usage_json,
            failure_kind_json,
            &update.failure_message,
        ],
    )
    .map_err(map_sqlite_err)?;

    let mut max_ts = finished_at_ms;
    for item in synthetic_items {
        let item_ts = u64_to_i64(item.created_at_ms, "synthetic_item.created_at_ms")?;
        max_ts = Some(max_ts.map_or(item_ts, |prev| prev.max(item_ts)));
    }
    if let Some(ts) = max_ts {
        tx.execute(
            "UPDATE conversations
             SET updated_at_ms = MAX(updated_at_ms, ?2)
             WHERE id = ?1",
            params![&conversation_id, ts],
        )
        .map_err(map_sqlite_err)?;
    }

    tx.commit().map_err(map_sqlite_err)
}

fn exec_recover_in_flight_turns(
    conn: &mut Connection,
    now_ms: u64,
) -> Result<CrashRecoveryReport, StorageError> {
    // Matches `TurnStatus::Running` ("running") plus defensive legacy aliases
    // ("streaming", "waiting_approval") if ever persisted externally.
    let in_flight: Vec<TurnRecord> = {
        let mut stmt = conn
            .prepare(
                "SELECT id, conversation_id, ord, status, started_at_ms, finished_at_ms,
                        interrupted_json, usage_json, failure_kind_json, failure_message
                 FROM turns
                 WHERE LOWER(status) IN ('running', 'streaming', 'waiting_approval')
                 ORDER BY conversation_id ASC, ord ASC, id ASC",
            )
            .map_err(map_sqlite_err)?;
        let rows = stmt
            .query_map([], map_turn_row_lenient)
            .map_err(map_sqlite_err)?;
        let mut turns = Vec::new();
        for row in rows {
            turns.push(row.map_err(map_sqlite_err)??);
        }
        turns
    };

    let mut report = CrashRecoveryReport::default();

    for turn in in_flight {
        let existing_items = query_list_turn_items(conn, &turn.id)?;
        let closure = close_interrupted_turn_from_items(
            &turn.id,
            &existing_items,
            None,
            InterruptReason::Crash,
            now_ms,
        );
        let update = TurnStatusUpdate {
            status: TurnStatus::Interrupted,
            finished_at_ms: Some(now_ms),
            interrupted: Some(closure.interrupted_info),
            usage: turn.usage,
            failure_kind: turn.failure_kind,
            failure_message: turn.failure_message,
        };

        exec_complete_interrupted_turn(conn, &turn.id, &closure.synthetic_items, &update)?;

        report.recovered_turns.push(turn.id);
        report.synthetic_tool_results_inserted += closure.synthetic_tool_results.len();
        report.expired_approvals += closure.closed_approvals.len();
    }

    Ok(report)
}

fn query_schema_version(conn: &Connection) -> Result<u32, StorageError> {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(map_sqlite_err)
}

fn query_journal_mode(conn: &Connection) -> Result<String, StorageError> {
    conn.pragma_query_value(None, "journal_mode", |row| row.get(0))
        .map_err(map_sqlite_err)
}

fn query_conversation_summary(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Option<ConversationSummary>, StorageError> {
    let row = conn
        .query_row(
            "SELECT c.id, c.title, c.archived, c.created_at_ms, c.updated_at_ms,
                    (SELECT COUNT(*) FROM turns t WHERE t.conversation_id = c.id) AS turn_count,
                    (SELECT i.content_json
                     FROM items i
                     JOIN turns t ON t.id = i.turn_id
                     WHERE t.conversation_id = c.id
                       AND i.kind IN ('text', 'audio_transcript')
                     ORDER BY t.ord DESC, i.ord DESC, i.id DESC
                     LIMIT 1) AS preview_content_json
             FROM conversations c
             WHERE c.id = ?1",
            params![conversation_id],
            map_conversation_summary_row,
        )
        .optional()
        .map_err(map_sqlite_err)?;

    row.transpose()
}

fn query_list_conversations(
    conn: &Connection,
    include_archived: bool,
) -> Result<Vec<ConversationSummary>, StorageError> {
    let sql = if include_archived {
        "SELECT c.id, c.title, c.archived, c.created_at_ms, c.updated_at_ms,
                (SELECT COUNT(*) FROM turns t WHERE t.conversation_id = c.id) AS turn_count,
                (SELECT i.content_json
                 FROM items i
                 JOIN turns t ON t.id = i.turn_id
                 WHERE t.conversation_id = c.id
                   AND i.kind IN ('text', 'audio_transcript')
                 ORDER BY t.ord DESC, i.ord DESC, i.id DESC
                 LIMIT 1) AS preview_content_json
         FROM conversations c
         ORDER BY c.updated_at_ms DESC, c.id ASC"
    } else {
        "SELECT c.id, c.title, c.archived, c.created_at_ms, c.updated_at_ms,
                (SELECT COUNT(*) FROM turns t WHERE t.conversation_id = c.id) AS turn_count,
                (SELECT i.content_json
                 FROM items i
                 JOIN turns t ON t.id = i.turn_id
                 WHERE t.conversation_id = c.id
                   AND i.kind IN ('text', 'audio_transcript')
                 ORDER BY t.ord DESC, i.ord DESC, i.id DESC
                 LIMIT 1) AS preview_content_json
         FROM conversations c
         WHERE c.archived = 0
         ORDER BY c.updated_at_ms DESC, c.id ASC"
    };

    let mut stmt = conn.prepare(sql).map_err(map_sqlite_err)?;
    let rows = stmt
        .query_map([], map_conversation_summary_row)
        .map_err(map_sqlite_err)?;

    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(map_sqlite_err)??);
    }
    Ok(out)
}

fn query_get_conversation(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Option<ConversationRecord>, StorageError> {
    // Wrap the three SELECTs in a single `BEGIN DEFERRED` read transaction so concurrent
    // writes cannot produce a torn header/turns/items snapshot.
    let tx = conn.unchecked_transaction().map_err(map_sqlite_err)?;
    let query_result = (|| -> Result<Option<ConversationRecord>, StorageError> {
        let header: Option<(String, String, bool, u64, u64)> = tx
            .query_row(
                "SELECT id, title, archived, created_at_ms, updated_at_ms
                 FROM conversations
                 WHERE id = ?1",
                params![conversation_id],
                |row| {
                    let id: String = row.get(0)?;
                    let title: String = row.get(1)?;
                    let archived_i: i64 = row.get(2)?;
                    let created_i: i64 = row.get(3)?;
                    let updated_i: i64 = row.get(4)?;
                    Ok((id, title, archived_i != 0, created_i, updated_i))
                },
            )
            .optional()
            .map_err(map_sqlite_err)?
            .map(|(id, title, archived, created_i, updated_i)| {
                Ok::<_, StorageError>((
                    id,
                    title,
                    archived,
                    i64_to_u64(created_i, "created_at_ms")?,
                    i64_to_u64(updated_i, "updated_at_ms")?,
                ))
            })
            .transpose()?;

        let Some((id, title, archived, created_at_ms, updated_at_ms)) = header else {
            return Ok(None);
        };

        let turns = query_list_turns(&tx, conversation_id)?;
        let items = query_list_items(&tx, conversation_id)?;

        Ok(Some(ConversationRecord {
            id,
            title,
            archived,
            created_at_ms,
            updated_at_ms,
            turns,
            items,
        }))
    })();

    // Explicitly close the read transaction so the WAL snapshot is never left open.
    let finish_result = tx.finish().map_err(map_sqlite_err);
    match (query_result, finish_result) {
        (Err(err), _) => Err(err),
        (Ok(_), Err(err)) => Err(err),
        (Ok(record), Ok(())) => Ok(record),
    }
}

fn query_get_turn(conn: &Connection, turn_id: &str) -> Result<Option<TurnRecord>, StorageError> {
    conn.query_row(
        "SELECT id, conversation_id, ord, status, started_at_ms, finished_at_ms,
                interrupted_json, usage_json, failure_kind_json, failure_message
         FROM turns
         WHERE id = ?1",
        params![turn_id],
        map_turn_row,
    )
    .optional()
    .map_err(map_sqlite_err)?
    .transpose()
}

fn query_list_turns(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Vec<TurnRecord>, StorageError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, conversation_id, ord, status, started_at_ms, finished_at_ms,
                    interrupted_json, usage_json, failure_kind_json, failure_message
             FROM turns
             WHERE conversation_id = ?1
             ORDER BY ord ASC, id ASC",
        )
        .map_err(map_sqlite_err)?;
    let rows = stmt
        .query_map(params![conversation_id], map_turn_row)
        .map_err(map_sqlite_err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(map_sqlite_err)??);
    }
    Ok(out)
}

fn query_list_items(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Vec<ConversationItem>, StorageError> {
    let mut stmt = conn
        .prepare(
            "SELECT i.id, i.turn_id, i.ord, i.role, i.kind, i.content_json,
                    i.provider_raw_json, i.thought_signature, i.created_at_ms
             FROM items i
             JOIN turns t ON t.id = i.turn_id
             WHERE t.conversation_id = ?1
             ORDER BY t.ord ASC, i.ord ASC, i.id ASC",
        )
        .map_err(map_sqlite_err)?;
    let rows = stmt
        .query_map(params![conversation_id], map_item_row)
        .map_err(map_sqlite_err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(map_sqlite_err)??);
    }
    Ok(out)
}

fn query_list_turn_items(
    conn: &Connection,
    turn_id: &str,
) -> Result<Vec<ConversationItem>, StorageError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, turn_id, ord, role, kind, content_json,
                    provider_raw_json, thought_signature, created_at_ms
             FROM items
             WHERE turn_id = ?1
             ORDER BY ord ASC, id ASC",
        )
        .map_err(map_sqlite_err)?;
    let rows = stmt
        .query_map(params![turn_id], map_item_row)
        .map_err(map_sqlite_err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(map_sqlite_err)??);
    }
    Ok(out)
}

fn query_referenced_blob_ids(conn: &Connection) -> Result<HashSet<String>, StorageError> {
    let mut stmt = conn
        .prepare("SELECT DISTINCT blob_id FROM blob_refs")
        .map_err(map_sqlite_err)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(map_sqlite_err)?;
    let mut out = HashSet::new();
    for row in rows {
        out.insert(row.map_err(map_sqlite_err)?);
    }
    Ok(out)
}

fn clean_single_line_unbounded(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_ws = true;
    for ch in raw.chars() {
        if is_bidi_control(ch) {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        out.push(ch);
        prev_ws = false;
    }
    out.trim().to_owned()
}

fn clean_multiline_unbounded(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        if is_bidi_control(ch) {
            continue;
        }
        if ch == '\t' {
            out.push(' ');
            continue;
        }
        if ch.is_control() && ch != '\n' {
            continue;
        }
        out.push(ch);
    }
    out.trim().to_owned()
}

fn validate_and_clean_memory_fields(
    key: &str,
    content: &str,
    category: &str,
) -> Result<(String, String, String, String), StorageError> {
    let clean_key = clean_single_line_unbounded(key);
    if clean_key.is_empty() {
        return Err(StorageError::InvalidInput(
            "memory key must not be empty".to_owned(),
        ));
    }
    if clean_key.chars().count() > MAX_MEMORY_KEY_CHARS {
        return Err(StorageError::InvalidInput(format!(
            "memory key exceeds maximum length of {MAX_MEMORY_KEY_CHARS} characters"
        )));
    }
    let key_norm = clean_key.to_lowercase();

    let clean_content = clean_multiline_unbounded(content);
    if clean_content.is_empty() {
        return Err(StorageError::InvalidInput(
            "memory content must not be empty".to_owned(),
        ));
    }
    if clean_content.chars().count() > MAX_MEMORY_CONTENT_CHARS {
        return Err(StorageError::InvalidInput(format!(
            "memory content exceeds maximum length of {MAX_MEMORY_CONTENT_CHARS} characters"
        )));
    }

    let raw_category = clean_single_line_unbounded(category);
    let clean_category = if raw_category.is_empty() {
        DEFAULT_MEMORY_CATEGORY.to_owned()
    } else {
        raw_category
    };
    if clean_category.chars().count() > MAX_MEMORY_CATEGORY_CHARS {
        return Err(StorageError::InvalidInput(format!(
            "memory category exceeds maximum length of {MAX_MEMORY_CATEGORY_CHARS} characters"
        )));
    }

    Ok((clean_key, key_norm, clean_content, clean_category))
}

fn map_memory_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<MemoryRecord, StorageError>> {
    let id: String = row.get(0)?;
    let key: String = row.get(1)?;
    let content: String = row.get(2)?;
    let category: String = row.get(3)?;
    let tainted_i: i64 = row.get(4)?;
    let created_i: i64 = row.get(5)?;
    let updated_i: i64 = row.get(6)?;
    let res = (|| {
        Ok(MemoryRecord {
            id,
            key,
            content,
            category,
            tainted: tainted_i != 0,
            created_at_ms: i64_to_u64(created_i, "memories.created_at_ms")?,
            updated_at_ms: i64_to_u64(updated_i, "memories.updated_at_ms")?,
        })
    })();
    Ok(res)
}

fn query_list_memories(conn: &Connection) -> Result<Vec<MemoryRecord>, StorageError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, mem_key, content, category, tainted, created_at_ms, updated_at_ms
             FROM memories
             ORDER BY updated_at_ms DESC, id ASC",
        )
        .map_err(map_sqlite_err)?;
    let rows = stmt
        .query_map([], map_memory_row)
        .map_err(map_sqlite_err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(map_sqlite_err)??);
    }
    Ok(out)
}

fn clean_lookup_memory_key(raw: &str) -> Option<String> {
    let cleaned = clean_single_line_unbounded(raw);
    if cleaned.is_empty() || cleaned.chars().count() > MAX_MEMORY_KEY_CHARS {
        return None;
    }
    Some(cleaned.to_lowercase())
}

fn query_get_memory(
    conn: &Connection,
    id_or_key: &str,
) -> Result<Option<MemoryRecord>, StorageError> {
    let by_id = conn
        .query_row(
            "SELECT id, mem_key, content, category, tainted, created_at_ms, updated_at_ms
             FROM memories
             WHERE id = ?1",
            params![id_or_key],
            map_memory_row,
        )
        .optional()
        .map_err(map_sqlite_err)?
        .transpose()?;
    if by_id.is_some() {
        return Ok(by_id);
    }

    let Some(key_norm) = clean_lookup_memory_key(id_or_key) else {
        return Ok(None);
    };
    conn.query_row(
        "SELECT id, mem_key, content, category, tainted, created_at_ms, updated_at_ms
         FROM memories
         WHERE mem_key_norm = ?1",
        params![key_norm],
        map_memory_row,
    )
    .optional()
    .map_err(map_sqlite_err)?
    .transpose()
}

fn is_cancelled(cancel: Option<&CancelCheck>) -> bool {
    cancel.is_some_and(|pred| pred())
}

fn exec_upsert_memory(
    conn: &mut Connection,
    key: &str,
    content: &str,
    category: &str,
    tainted: bool,
    now_ms: u64,
    cancel: Option<&CancelCheck>,
) -> Result<MemoryRecord, StorageError> {
    if is_cancelled(cancel) {
        return Err(StorageError::Cancelled);
    }
    let (clean_key, key_norm, clean_content, clean_category) =
        validate_and_clean_memory_fields(key, content, category)?;
    let ts = u64_to_i64(now_ms, "memories.now_ms")?;

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite_err)?;

    if is_cancelled(cancel) {
        return Err(StorageError::Cancelled);
    }

    let existing: Option<(String, i64, i64)> = tx
        .query_row(
            "SELECT id, created_at_ms, updated_at_ms FROM memories WHERE mem_key_norm = ?1",
            params![&key_norm],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(map_sqlite_err)?;

    let record = if let Some((existing_id, created_i, prev_updated_i)) = existing {
        let next_updated_i = prev_updated_i.max(ts);
        tx.execute(
            "UPDATE memories
             SET mem_key = ?2,
                 content = ?3,
                 category = ?4,
                 tainted = ?5,
                 updated_at_ms = ?6
             WHERE id = ?1",
            params![
                &existing_id,
                &clean_key,
                &clean_content,
                &clean_category,
                i64::from(tainted),
                next_updated_i,
            ],
        )
        .map_err(map_sqlite_err)?;
        MemoryRecord {
            id: existing_id,
            key: clean_key,
            content: clean_content,
            category: clean_category,
            tainted,
            created_at_ms: i64_to_u64(created_i, "memories.created_at_ms")?,
            updated_at_ms: i64_to_u64(next_updated_i, "memories.updated_at_ms")?,
        }
    } else {
        let count: i64 = tx
            .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
            .map_err(map_sqlite_err)?;
        if count >= MAX_MEMORIES as i64 {
            return Err(StorageError::Conflict(format!(
                "memory capacity limit reached ({MAX_MEMORIES})"
            )));
        }
        let nonce = MEMORY_ID_NONCE.fetch_add(1, Ordering::Relaxed);
        let id = format!("mem-{now_ms}-{nonce}");
        tx.execute(
            "INSERT INTO memories (
                id, mem_key, mem_key_norm, content, category, tainted, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![
                &id,
                &clean_key,
                &key_norm,
                &clean_content,
                &clean_category,
                i64::from(tainted),
                ts,
            ],
        )
        .map_err(map_sqlite_err)?;
        MemoryRecord {
            id,
            key: clean_key,
            content: clean_content,
            category: clean_category,
            tainted,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        }
    };

    if is_cancelled(cancel) {
        return Err(StorageError::Cancelled);
    }

    tx.commit().map_err(map_sqlite_err)?;
    Ok(record)
}

fn exec_update_memory(
    conn: &mut Connection,
    id: &str,
    key: &str,
    content: &str,
    category: &str,
    tainted: bool,
    now_ms: u64,
) -> Result<MemoryRecord, StorageError> {
    let (clean_key, key_norm, clean_content, clean_category) =
        validate_and_clean_memory_fields(key, content, category)?;
    let ts = u64_to_i64(now_ms, "memories.now_ms")?;

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite_err)?;

    let existing: Option<(i64, i64)> = tx
        .query_row(
            "SELECT created_at_ms, updated_at_ms FROM memories WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(map_sqlite_err)?;

    let Some((created_i, prev_updated_i)) = existing else {
        return Err(StorageError::NotFound(format!("memory `{id}`")));
    };

    let duplicate_id: Option<String> = tx
        .query_row(
            "SELECT id FROM memories WHERE mem_key_norm = ?1 AND id != ?2",
            params![&key_norm, id],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sqlite_err)?;
    if duplicate_id.is_some() {
        return Err(StorageError::Conflict(format!(
            "memory key `{clean_key}` already exists"
        )));
    }

    let next_updated_i = prev_updated_i.max(ts);
    tx.execute(
        "UPDATE memories
         SET mem_key = ?2,
             mem_key_norm = ?3,
             content = ?4,
             category = ?5,
             tainted = ?6,
             updated_at_ms = ?7
         WHERE id = ?1",
        params![
            id,
            &clean_key,
            &key_norm,
            &clean_content,
            &clean_category,
            i64::from(tainted),
            next_updated_i,
        ],
    )
    .map_err(map_sqlite_err)?;

    tx.commit().map_err(map_sqlite_err)?;
    Ok(MemoryRecord {
        id: id.to_owned(),
        key: clean_key,
        content: clean_content,
        category: clean_category,
        tainted,
        created_at_ms: i64_to_u64(created_i, "memories.created_at_ms")?,
        updated_at_ms: i64_to_u64(next_updated_i, "memories.updated_at_ms")?,
    })
}

fn exec_delete_memory(
    conn: &mut Connection,
    id_or_key: &str,
    cancel: Option<&CancelCheck>,
) -> Result<bool, StorageError> {
    if is_cancelled(cancel) {
        return Err(StorageError::Cancelled);
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite_err)?;
    if is_cancelled(cancel) {
        return Err(StorageError::Cancelled);
    }
    let by_id = tx
        .execute("DELETE FROM memories WHERE id = ?1", params![id_or_key])
        .map_err(map_sqlite_err)?;
    if by_id > 0 {
        if is_cancelled(cancel) {
            return Err(StorageError::Cancelled);
        }
        tx.commit().map_err(map_sqlite_err)?;
        return Ok(true);
    }

    let by_key = if let Some(key_norm) = clean_lookup_memory_key(id_or_key) {
        tx.execute(
            "DELETE FROM memories WHERE mem_key_norm = ?1",
            params![key_norm],
        )
        .map_err(map_sqlite_err)?
    } else {
        0
    };
    if is_cancelled(cancel) {
        return Err(StorageError::Cancelled);
    }
    tx.commit().map_err(map_sqlite_err)?;
    Ok(by_key > 0)
}

fn exec_clear_memories(conn: &mut Connection) -> Result<u64, StorageError> {
    let changed = conn
        .execute("DELETE FROM memories", [])
        .map_err(map_sqlite_err)?;
    Ok(changed as u64)
}

fn map_conversation_summary_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<ConversationSummary, StorageError>> {
    let id: String = row.get(0)?;
    let title: String = row.get(1)?;
    let archived_i: i64 = row.get(2)?;
    let created_i: i64 = row.get(3)?;
    let updated_i: i64 = row.get(4)?;
    let turn_count_i: i64 = row.get(5)?;
    let preview_json: Option<String> = row.get(6)?;

    let preview_text = preview_json.and_then(|json| extract_preview_text(&json));

    let res = (|| {
        Ok(ConversationSummary {
            id,
            title,
            archived: archived_i != 0,
            created_at_ms: i64_to_u64(created_i, "created_at_ms")?,
            updated_at_ms: i64_to_u64(updated_i, "updated_at_ms")?,
            turn_count: i64_to_u64(turn_count_i, "turn_count")?,
            preview_text,
        })
    })();
    Ok(res)
}

fn extract_preview_text(content_json: &str) -> Option<String> {
    let content: ItemContent = serde_json::from_str(content_json).ok()?;
    let raw = match content {
        ItemContent::Text { markdown, .. } => markdown,
        ItemContent::AudioTranscript { transcript, .. } => transcript,
        _ => return None,
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    const MAX_PREVIEW_CHARS: usize = 120;
    let mut chars = trimmed.chars();
    let preview: String = chars.by_ref().take(MAX_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{preview}…"))
    } else {
        Some(preview)
    }
}

fn map_turn_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<TurnRecord, StorageError>> {
    map_turn_row_inner(row, false)
}

fn map_turn_row_lenient(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<TurnRecord, StorageError>> {
    map_turn_row_inner(row, true)
}

fn map_turn_row_inner(
    row: &rusqlite::Row<'_>,
    allow_legacy_running: bool,
) -> rusqlite::Result<Result<TurnRecord, StorageError>> {
    let id: String = row.get(0)?;
    let conversation_id: String = row.get(1)?;
    let ord_i: i64 = row.get(2)?;
    let status_s: String = row.get(3)?;
    let started_i: i64 = row.get(4)?;
    let finished_i: Option<i64> = row.get(5)?;
    let interrupted_json: Option<String> = row.get(6)?;
    let usage_json: Option<String> = row.get(7)?;
    let failure_kind_json: Option<String> = row.get(8)?;
    let failure_message: Option<String> = row.get(9)?;

    let res = (|| {
        let status = match TurnStatus::parse(&status_s) {
            Some(status) => status,
            None if allow_legacy_running
                && matches!(
                    status_s.to_ascii_lowercase().as_str(),
                    "streaming" | "waiting_approval"
                ) =>
            {
                TurnStatus::Running
            }
            None => {
                return Err(StorageError::Serialization(format!(
                    "unknown turn status `{status_s}`"
                )));
            }
        };
        let interrupted: Option<InterruptedTurnInfo> = deserialize_opt_json(interrupted_json)?;
        let usage: Option<UsageStats> = deserialize_opt_json(usage_json)?;
        let failure_kind: Option<TurnFailureKind> = deserialize_opt_json(failure_kind_json)?;

        Ok(TurnRecord {
            id,
            conversation_id,
            ord: i64_to_u64(ord_i, "turn.ord")?,
            status,
            started_at_ms: i64_to_u64(started_i, "turn.started_at_ms")?,
            finished_at_ms: finished_i
                .map(|v| i64_to_u64(v, "turn.finished_at_ms"))
                .transpose()?,
            interrupted,
            usage,
            failure_kind,
            failure_message,
        })
    })();
    Ok(res)
}

fn map_item_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<ConversationItem, StorageError>> {
    let id: String = row.get(0)?;
    let turn_id: String = row.get(1)?;
    let ord_i: i64 = row.get(2)?;
    let role_s: String = row.get(3)?;
    let kind_s: String = row.get(4)?;
    let content_json: String = row.get(5)?;
    let provider_raw_json: Option<String> = row.get(6)?;
    let thought_signature: Option<String> = row.get(7)?;
    let created_i: i64 = row.get(8)?;

    let res = (|| {
        let role = ItemRole::parse(&role_s).ok_or_else(|| {
            StorageError::Serialization(format!("unknown item role `{role_s}`"))
        })?;
        let kind = ItemKind::parse(&kind_s).ok_or_else(|| {
            StorageError::Serialization(format!("unknown item kind `{kind_s}`"))
        })?;
        Ok(ConversationItem {
            id,
            turn_id,
            ord: i64_to_u64(ord_i, "item.ord")?,
            role,
            kind,
            content_json,
            provider_raw_json,
            thought_signature,
            created_at_ms: i64_to_u64(created_i, "item.created_at_ms")?,
        })
    })();
    Ok(res)
}

fn serialize_opt_json<T: serde::Serialize>(value: &Option<T>) -> Result<Option<String>, StorageError> {
    value
        .as_ref()
        .map(|v| {
            serde_json::to_string(v).map_err(|err| StorageError::Serialization(err.to_string()))
        })
        .transpose()
}

fn deserialize_opt_json<T: serde::de::DeserializeOwned>(
    value: Option<String>,
) -> Result<Option<T>, StorageError> {
    value
        .map(|s| {
            serde_json::from_str(&s).map_err(|err| StorageError::Serialization(err.to_string()))
        })
        .transpose()
}

fn u64_to_i64(value: u64, field: &str) -> Result<i64, StorageError> {
    i64::try_from(value).map_err(|_| {
        StorageError::InvalidInput(format!("{field} value `{value}` exceeds SQLite i64 range"))
    })
}

fn i64_to_u64(value: i64, field: &str) -> Result<u64, StorageError> {
    u64::try_from(value).map_err(|_| {
        StorageError::Serialization(format!("negative integer `{value}` stored in `{field}`"))
    })
}

fn map_sqlite_err(err: rusqlite::Error) -> StorageError {
    match &err {
        rusqlite::Error::SqliteFailure(ffi_err, msg) => match ffi_err.code {
            ErrorCode::ConstraintViolation => {
                // Distinguish foreign key violations from uniqueness / primary key conflicts.
                if ffi_err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY {
                    StorageError::NotFound(
                        msg.clone()
                            .unwrap_or_else(|| "foreign key target not found".to_owned()),
                    )
                } else {
                    StorageError::Conflict(msg.clone().unwrap_or_else(|| err.to_string()))
                }
            }
            _ => StorageError::Backend(err.to_string()),
        },
        _ => StorageError::Backend(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use furifuri_core::{ApprovalStatus, BlobStore, CancelPolicy};
    use serde_json::json;

    static TEST_DIR_NONCE: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let nonce = TEST_DIR_NONCE.fetch_add(1, Ordering::Relaxed);
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "furifuri-storage-{label}-{}-{nonce}-{ts}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sample_turn(id: &str, conv_id: &str, ord: u64, status: TurnStatus, ts: u64) -> TurnRecord {
        TurnRecord {
            id: id.to_owned(),
            conversation_id: conv_id.to_owned(),
            ord,
            status,
            started_at_ms: ts,
            finished_at_ms: None,
            interrupted: None,
            usage: None,
            failure_kind: None,
            failure_message: None,
        }
    }

    #[test]
    fn wal_persistence_across_reopen_and_idempotent_migrations() {
        let dir = TempDir::new("wal-reopen");
        let db_path = dir.path.join("nested").join("furifuri.db");

        {
            let store = SqliteConversationStore::open(&db_path).expect("open sqlite store");
            assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
            assert_eq!(store.journal_mode().unwrap().to_ascii_lowercase(), "wal");

            let created = store
                .create_conversation("conv-1", "First Chat", 100)
                .expect("create conversation");
            assert_eq!(created.id, "conv-1");
            assert_eq!(created.turn_count, 0);

            store
                .start_turn(&sample_turn("t1", "conv-1", 0, TurnStatus::Running, 110))
                .expect("start turn");

            let item = ConversationItem::from_content(
                "item-1",
                "t1",
                0,
                ItemRole::Model,
                &ItemContent::FunctionCall {
                    call_id: "call-42".into(),
                    name: "search".into(),
                    args_json: r#"{"q":"wal"}"#.into(),
                    cancel_policy: CancelPolicy::Abortable,
                },
                Some(r#"{"functionCall":{"name":"search"},"thoughtSignature":"sig-abc"}"#.into()),
                Some("sig-abc".into()),
                120,
            )
            .unwrap();
            store.append_item(&item).expect("append item");

            store
                .update_turn_status(
                    "t1",
                    &TurnStatusUpdate {
                        status: TurnStatus::Completed,
                        finished_at_ms: Some(150),
                        interrupted: None,
                        usage: Some(UsageStats {
                            input_tokens: 10,
                            output_tokens: 20,
                            cached_input_tokens: 5,
                            reasoning_tokens: 3,
                            total_tokens: 30,
                        }),
                        failure_kind: None,
                        failure_message: None,
                    },
                )
                .expect("complete turn");

            let start = Instant::now();
            store.shutdown().expect("graceful shutdown");
            assert!(
                start.elapsed() < Duration::from_millis(150),
                "shutdown exceeded NSH 150ms exit budget: {:?}",
                start.elapsed()
            );
            // Calling shutdown twice is idempotent.
            store.shutdown().expect("second shutdown is a no-op");
        }

        // Reopen existing WAL database (migration must be idempotent and preserve all data).
        let reopened = SqliteConversationStore::open(&db_path).expect("reopen sqlite store");
        assert_eq!(reopened.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        assert_eq!(reopened.journal_mode().unwrap().to_ascii_lowercase(), "wal");

        let record = reopened
            .get_conversation("conv-1")
            .expect("get conversation")
            .expect("conversation must persist across reopen");
        assert_eq!(record.title, "First Chat");
        assert_eq!(record.updated_at_ms, 150);
        assert_eq!(record.turns.len(), 1);
        assert_eq!(record.turns[0].status, TurnStatus::Completed);
        assert_eq!(record.turns[0].usage.as_ref().unwrap().total_tokens, 30);
        assert_eq!(record.items.len(), 1);
        assert_eq!(record.items[0].thought_signature.as_deref(), Some("sig-abc"));
        assert!(record.items[0].provider_raw_json.is_some());

        // Rename & archive lifecycle.
        let renamed = reopened
            .rename_conversation("conv-1", "Renamed Chat", 200)
            .expect("rename conversation");
        assert_eq!(renamed.title, "Renamed Chat");
        assert_eq!(renamed.updated_at_ms, 200);

        let archived = reopened
            .set_conversation_archived("conv-1", true, 210)
            .expect("archive conversation");
        assert!(archived.archived);
        assert!(reopened.list_conversations(false).unwrap().is_empty());
        assert_eq!(reopened.list_conversations(true).unwrap().len(), 1);
    }

    #[test]
    fn concurrent_wal_reads_and_writes_succeed_without_lock_errors() {
        let dir = TempDir::new("wal-concurrent");
        let db_path = dir.path.join("concurrent.db");
        let store = Arc::new(SqliteConversationStore::open(&db_path).expect("open wal db"));

        store
            .create_conversation("conv-c", "Concurrent", 1)
            .expect("create conversation");

        let writer_count = 4usize;
        let turns_per_writer = 15usize;
        let reader_count = 4usize;

        let mut handles = Vec::new();

        for w in 0..writer_count {
            let store = Arc::clone(&store);
            handles.push(thread::spawn(move || {
                for i in 0..turns_per_writer {
                    let ord = (w * turns_per_writer + i) as u64;
                    let turn_id = format!("t-{w}-{i}");
                    store
                        .start_turn(&sample_turn(
                            &turn_id,
                            "conv-c",
                            ord,
                            TurnStatus::Running,
                            10 + ord,
                        ))
                        .expect("concurrent start_turn");
                    let item = ConversationItem::from_content(
                        format!("item-{w}-{i}"),
                        &turn_id,
                        0,
                        ItemRole::User,
                        &ItemContent::Text {
                            markdown: format!("message {w}:{i}"),
                            tainted_context: false,
                        },
                        None,
                        None,
                        10 + ord,
                    )
                    .unwrap();
                    store.append_item(&item).expect("concurrent append_item");
                    store
                        .update_turn_status(
                            &turn_id,
                            &TurnStatusUpdate {
                                status: TurnStatus::Completed,
                                finished_at_ms: Some(100 + ord),
                                interrupted: None,
                                usage: None,
                                failure_kind: None,
                                failure_message: None,
                            },
                        )
                        .expect("concurrent update_turn_status");
                }
            }));
        }

        for _ in 0..reader_count {
            let store = Arc::clone(&store);
            handles.push(thread::spawn(move || {
                for _ in 0..40 {
                    let _ = store.list_conversations(true).expect("concurrent list_conversations");
                    let _ = store.list_turns("conv-c").expect("concurrent list_turns");
                    let _ = store.list_items("conv-c").expect("concurrent list_items");
                }
            }));
        }

        for handle in handles {
            handle.join().expect("worker thread panicked");
        }

        let total = writer_count * turns_per_writer;
        assert_eq!(store.list_turns("conv-c").unwrap().len(), total);
        assert_eq!(store.list_items("conv-c").unwrap().len(), total);
        let summary = store.list_conversations(false).unwrap().pop().unwrap();
        assert_eq!(summary.turn_count, total as u64);
        assert!(summary.preview_text.is_some());
    }

    #[test]
    fn complete_interrupted_turn_is_single_transaction_and_rolls_back_on_error() {
        let store = SqliteConversationStore::open_in_memory().expect("open in-memory db");
        store.create_conversation("c1", "Atomicity", 10).unwrap();
        store
            .start_turn(&sample_turn("t1", "c1", 0, TurnStatus::Running, 20))
            .unwrap();

        let existing = ConversationItem::from_content(
            "existing-item",
            "t1",
            0,
            ItemRole::Model,
            &ItemContent::FunctionCall {
                call_id: "call-1".into(),
                name: "lookup".into(),
                args_json: "{}".into(),
                cancel_policy: CancelPolicy::Abortable,
            },
            None,
            None,
            25,
        )
        .unwrap();
        store.append_item(&existing).unwrap();

        // Second synthetic item intentionally collides on primary key `existing-item`,
        // forcing the single SQLite transaction to roll back both the first synthetic item
        // AND the turn status / conversation updated_at_ms update.
        let valid_synth = ConversationItem::from_content(
            "synth-ok",
            "t1",
            1,
            ItemRole::Tool,
            &ItemContent::FunctionResponse {
                call_id: "call-1".into(),
                name: "lookup".into(),
                response: json!({"cancelled": true}),
                is_error: true,
                cancelled: true,
                attachments: Vec::new(),
                tainted_context: false,
            },
            None,
            None,
            50,
        )
        .unwrap();
        let colliding_synth = ConversationItem::from_content(
            "existing-item",
            "t1",
            2,
            ItemRole::System,
            &ItemContent::SystemNotice {
                text: "collide".into(),
            },
            None,
            None,
            51,
        )
        .unwrap();
        let update = TurnStatusUpdate {
            status: TurnStatus::Interrupted,
            finished_at_ms: Some(60),
            interrupted: Some(InterruptedTurnInfo {
                generated: "partial".into(),
                spoken_until: Some(4),
                reason: InterruptReason::UserBargeIn,
                spoken_text: None,
                spoken_extras: Vec::new(),
            }),
            usage: None,
            failure_kind: None,
            failure_message: None,
        };

        let err = store
            .complete_interrupted_turn("t1", &[valid_synth.clone(), colliding_synth], &update)
            .expect_err("collision must roll back entire transaction");
        assert!(matches!(err, StorageError::Conflict(_)));

        // Verify rollback: turn is still Running, `synth-ok` was NOT inserted, updated_at_ms stayed 25.
        let turn = store.get_turn("t1").unwrap().unwrap();
        assert_eq!(turn.status, TurnStatus::Running);
        assert!(turn.interrupted.is_none());
        assert_eq!(store.list_turn_items("t1").unwrap().len(), 1);
        assert_eq!(store.get_conversation("c1").unwrap().unwrap().updated_at_ms, 25);

        // Now commit validly in a single transaction.
        store
            .complete_interrupted_turn("t1", &[valid_synth], &update)
            .expect("valid complete_interrupted_turn succeeds");

        let turn = store.get_turn("t1").unwrap().unwrap();
        assert_eq!(turn.status, TurnStatus::Interrupted);
        assert_eq!(turn.finished_at_ms, Some(60));
        assert_eq!(
            turn.interrupted.as_ref().unwrap().reason,
            InterruptReason::UserBargeIn
        );
        assert_eq!(turn.interrupted.as_ref().unwrap().spoken_until, Some(4));
        assert_eq!(store.list_turn_items("t1").unwrap().len(), 2);
        assert_eq!(store.get_conversation("c1").unwrap().unwrap().updated_at_ms, 60);
    }

    #[test]
    fn startup_crash_recovery_is_idempotent_and_closes_tools_and_approvals() {
        let dir = TempDir::new("crash-recovery");
        let db_path = dir.path.join("recovery.db");

        {
            let store = SqliteConversationStore::open(&db_path).unwrap();
            store.create_conversation("c1", "Crash Test", 10).unwrap();
            store
                .start_turn(&sample_turn("t-crash", "c1", 0, TurnStatus::Running, 20))
                .unwrap();

            let items = vec![
                ConversationItem::from_content(
                    "i-text",
                    "t-crash",
                    0,
                    ItemRole::Model,
                    &ItemContent::Text {
                        markdown: "Working on it...".into(),
                        tainted_context: false,
                    },
                    None,
                    None,
                    21,
                )
                .unwrap(),
                ConversationItem::from_content(
                    "i-fc",
                    "t-crash",
                    1,
                    ItemRole::Model,
                    &ItemContent::FunctionCall {
                        call_id: "call-unpaired".into(),
                        name: "read_notes".into(),
                        args_json: "{}".into(),
                        cancel_policy: CancelPolicy::Abortable,
                    },
                    None,
                    Some("sig-crash".into()),
                    22,
                )
                .unwrap(),
                ConversationItem::from_content(
                    "i-ap",
                    "t-crash",
                    2,
                    ItemRole::System,
                    &ItemContent::ApprovalRequest {
                        request_id: "req-pending".into(),
                        tool_name: "delete_tmp".into(),
                        summary: "Delete tmp".into(),
                        args_json: "{}".into(),
                        block_id: Some("ap-blk".into()),
                        risk_reason: None,
                        tainted_triggered: false,
                        approval_binding_hash: None,
                        target_rect: None,
                        allow_app_for_turn: false,
                        target_app_label: None,
                    },
                    None,
                    None,
                    23,
                )
                .unwrap(),
            ];
            store.append_items(&items).unwrap();
            store.shutdown().unwrap();
        }

        // Simulate restart and run startup recovery twice.
        let store = SqliteConversationStore::open(&db_path).unwrap();
        let report1 = store
            .recover_incomplete_turns(500)
            .expect("first crash recovery");
        assert_eq!(report1.recovered_turns, vec!["t-crash"]);
        assert_eq!(report1.synthetic_tool_results_inserted, 1);
        assert_eq!(report1.expired_approvals, 1);

        let turn = store.get_turn("t-crash").unwrap().unwrap();
        assert_eq!(turn.status, TurnStatus::Interrupted);
        assert_eq!(turn.finished_at_ms, Some(500));
        let info = turn.interrupted.expect("interrupted info must be saved");
        assert_eq!(info.reason, InterruptReason::Crash);
        assert_eq!(info.generated, "Working on it...");
        assert_eq!(info.spoken_until, None);

        let items = store.list_turn_items("t-crash").unwrap();
        assert_eq!(items.len(), 5);
        assert!(matches!(
            items[3].decode_content().unwrap(),
            ItemContent::FunctionResponse {
                ref call_id,
                is_error: true,
                cancelled: true,
                ..
            } if call_id == "call-unpaired"
        ));
        assert!(matches!(
            items[4].decode_content().unwrap(),
            ItemContent::ApprovalDecision {
                ref request_id,
                status: ApprovalStatus::Expired,
                ..
            } if request_id == "req-pending"
        ));

        // Second run is a clean idempotent no-op.
        let report2 = store
            .recover_in_flight_turns(600)
            .expect("second crash recovery");
        assert_eq!(report2, CrashRecoveryReport::default());
        assert_eq!(store.list_turn_items("t-crash").unwrap().len(), 5);
    }

    #[test]
    fn blob_refs_auto_track_cascade_on_delete_and_integrate_with_blob_store_gc() {
        let dir = TempDir::new("blob-gc");
        let db_path = dir.path.join("furifuri.db");
        let blobs_dir = dir.path.join("blobs");

        let store = SqliteConversationStore::open(&db_path).unwrap();
        let blobs = BlobStore::open(blobs_dir).expect("open blob store");

        let rec1 = blobs.put(b"png-bytes-keep-1", "image/png").unwrap();
        let rec2 = blobs.put(b"png-bytes-delete-2", "image/png").unwrap();
        let rec3 = blobs.put(b"audio-bytes-keep-3", "audio/wav").unwrap();

        store.create_conversation("c-keep", "Keep", 10).unwrap();
        store.create_conversation("c-del", "Delete", 10).unwrap();
        store
            .start_turn(&sample_turn("t-keep", "c-keep", 0, TurnStatus::Completed, 11))
            .unwrap();
        store
            .start_turn(&sample_turn("t-del", "c-del", 0, TurnStatus::Completed, 11))
            .unwrap();

        // ImageRef & AudioTranscript items automatically populate blob_refs.
        store
            .append_items(&[
                ConversationItem::from_content(
                    "img-keep",
                    "t-keep",
                    0,
                    ItemRole::User,
                    &ItemContent::ImageRef {
                        blob_id: rec1.blob_id.clone(),
                        mime: "image/png".into(),
                        width: Some(10),
                        height: Some(10),
                        byte_len: rec1.byte_len,
                        caption: None,
                    },
                    None,
                    None,
                    12,
                )
                .unwrap(),
                ConversationItem::from_content(
                    "aud-keep",
                    "t-keep",
                    1,
                    ItemRole::User,
                    &ItemContent::AudioTranscript {
                        blob_id: Some(rec3.blob_id.clone()),
                        transcript: "hello".into(),
                        duration_ms: 500,
                        tainted_context: false,
                    },
                    None,
                    None,
                    13,
                )
                .unwrap(),
                ConversationItem::from_content(
                    "img-del",
                    "t-del",
                    0,
                    ItemRole::User,
                    &ItemContent::ImageRef {
                        blob_id: rec2.blob_id.clone(),
                        mime: "image/png".into(),
                        width: Some(20),
                        height: Some(20),
                        byte_len: rec2.byte_len,
                        caption: None,
                    },
                    None,
                    None,
                    14,
                )
                .unwrap(),
            ])
            .unwrap();

        // Explicit duplicate add_blob_refs does not conflict.
        store
            .add_blob_refs(&[BlobRefRecord {
                blob_id: rec1.blob_id.clone(),
                conversation_id: "c-keep".into(),
                turn_id: "t-keep".into(),
                item_id: Some("img-keep".into()),
                created_at_ms: 12,
            }])
            .unwrap();

        let refs_before = store.referenced_blob_ids().unwrap();
        assert_eq!(refs_before.len(), 3);
        assert!(refs_before.contains(&rec1.blob_id));
        assert!(refs_before.contains(&rec2.blob_id));
        assert!(refs_before.contains(&rec3.blob_id));

        // Deleting `c-del` cascades turns, items, and blob_refs for `rec2`.
        assert!(store.delete_conversation("c-del").unwrap());
        assert!(!store.delete_conversation("c-del").unwrap());

        let refs_after = store.referenced_blob_ids().unwrap();
        assert_eq!(refs_after.len(), 2);
        assert!(refs_after.contains(&rec1.blob_id));
        assert!(refs_after.contains(&rec3.blob_id));
        assert!(!refs_after.contains(&rec2.blob_id));

        // Feed referenced_blob_ids into BlobStore::gc_unreferenced with zero grace period.
        let gc = blobs
            .gc_unreferenced(
                &refs_after,
                Duration::ZERO,
                SystemTime::now() + Duration::from_secs(1),
            )
            .expect("blob gc");
        assert_eq!(gc.deleted_blobs, 1);
        assert_eq!(gc.kept_referenced, 2);
        assert!(blobs.get(&rec1.blob_id).is_some());
        assert!(blobs.get(&rec3.blob_id).is_some());
        assert!(blobs.get(&rec2.blob_id).is_none());
    }

    #[test]
    fn pooled_reader_drops_non_autocommit_connection_instead_of_returning_to_pool() {
        let dir = TempDir::new("pooled-reader-autocommit");
        let db_path = dir.path.join("reader-guard.db");
        let store = SqliteConversationStore::open(&db_path).expect("open wal db");
        store.create_conversation("c1", "Guard", 10).unwrap();

        // Normal read via get_conversation closes its BEGIN DEFERRED transaction and returns
        // a clean autocommit reader to the pool.
        assert!(store.get_conversation("c1").unwrap().is_some());
        assert!(store.get_conversation("missing").unwrap().is_none());
        assert_eq!(store.read_pool.lock().unwrap().len(), 1);

        // Simulate a reader whose transaction was left open (is_autocommit() == false).
        {
            let reader = store.checkout_reader().expect("checkout reader");
            assert_eq!(store.read_pool.lock().unwrap().len(), 0);
            reader
                .conn()
                .execute_batch("BEGIN DEFERRED;")
                .expect("start unclosed read transaction");
            assert!(!reader.conn().is_autocommit());
        }

        // PooledReader::drop MUST discard the dirty connection rather than returning it to pool.
        assert_eq!(
            store.read_pool.lock().unwrap().len(),
            0,
            "connection with unclosed transaction must not be returned to read pool"
        );

        // Subsequent reads allocate a fresh healthy reader and succeed cleanly.
        assert!(store.get_conversation("c1").unwrap().is_some());
        assert_eq!(store.read_pool.lock().unwrap().len(), 1);
    }

    #[test]
    fn append_item_rejects_corrupted_content_json_without_inserting_row() {
        let store = SqliteConversationStore::open_in_memory().expect("open in-memory db");
        store.create_conversation("c1", "Malformed", 10).unwrap();
        store
            .start_turn(&sample_turn("t1", "c1", 0, TurnStatus::Running, 20))
            .unwrap();

        let bad_item = ConversationItem {
            id: "bad-1".to_owned(),
            turn_id: "t1".to_owned(),
            ord: 0,
            role: ItemRole::User,
            kind: ItemKind::ImageRef,
            content_json: "{not valid json".to_owned(),
            provider_raw_json: None,
            thought_signature: None,
            created_at_ms: 21,
        };

        let err = store
            .append_item(&bad_item)
            .expect_err("malformed content_json must fail loudly");
        assert!(matches!(err, StorageError::Serialization(_)));
        assert!(store.list_turn_items("t1").unwrap().is_empty());
        assert!(store.referenced_blob_ids().unwrap().is_empty());
    }

    #[test]
    fn shutdown_reports_writer_disconnect_error_and_remains_idempotent_afterward() {
        let (dead_tx, dead_rx) = mpsc::channel::<WriteCommand>();
        drop(dead_rx);
        let join = thread::spawn(|| {});
        let broken_store = SqliteConversationStore {
            mode: StoreMode::InMemory,
            writer: Mutex::new(Some(WriterHandle { tx: dead_tx, join })),
            read_pool: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        };

        let err = broken_store
            .shutdown()
            .expect_err("disconnected writer channel must surface Backend error");
        assert!(matches!(err, StorageError::Backend(_)));
        // Second call is idempotent Ok(()).
        broken_store
            .shutdown()
            .expect("second shutdown after failure must be idempotent Ok");

        // Also cover writer thread panicking while handling Shutdown (dropping reply channel).
        let (panic_tx, panic_rx) = mpsc::channel::<WriteCommand>();
        let panic_join = thread::spawn(move || {
            if let Ok(WriteCommand::Shutdown { reply }) = panic_rx.recv() {
                drop(reply);
                panic!("simulated writer panic during shutdown");
            }
        });
        let panicking_store = SqliteConversationStore {
            mode: StoreMode::InMemory,
            writer: Mutex::new(Some(WriterHandle {
                tx: panic_tx,
                join: panic_join,
            })),
            read_pool: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        };
        let err = panicking_store
            .shutdown()
            .expect_err("writer panic during shutdown must surface Backend error");
        assert!(matches!(err, StorageError::Backend(_)));
        panicking_store
            .shutdown()
            .expect("idempotent second shutdown returns Ok");
    }

    #[test]
    fn no_ckpt_on_close_replays_and_truncates_wal_losslessly_on_reopen() {
        let dir = TempDir::new("no-ckpt-reopen");
        let db_path = dir.path.join("furifuri.sqlite");
        let wal_path = dir.path.join("furifuri.sqlite-wal");

        {
            let store = SqliteConversationStore::open(&db_path).expect("open wal db");
            store
                .create_conversation("c-wal", "NoCkptOnClose", 100)
                .unwrap();
            store
                .start_turn(&sample_turn("t-wal", "c-wal", 0, TurnStatus::Running, 110))
                .unwrap();
            let item = ConversationItem::from_content(
                "item-wal",
                "t-wal",
                0,
                ItemRole::Model,
                &ItemContent::Text {
                    markdown: "Persisted via WAL without exit checkpoint.".into(),
                    tainted_context: false,
                },
                None,
                None,
                120,
            )
            .unwrap();
            store.append_item(&item).unwrap();
            store
                .update_turn_status(
                    "t-wal",
                    &TurnStatusUpdate {
                        status: TurnStatus::Completed,
                        finished_at_ms: Some(130),
                        interrupted: None,
                        usage: None,
                        failure_kind: None,
                        failure_message: None,
                    },
                )
                .unwrap();
            store.shutdown().expect("fast NO_CKPT_ON_CLOSE shutdown");
        }

        // With SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, WAL frames remain on disk until next open.
        assert!(
            wal_path.exists() && fs::metadata(&wal_path).unwrap().len() > 0,
            "expected non-empty WAL file after NO_CKPT_ON_CLOSE shutdown"
        );

        // Reopen replays WAL and runs startup `PRAGMA wal_checkpoint(TRUNCATE)`.
        {
            let reopened = SqliteConversationStore::open(&db_path).expect("reopen wal db");
            assert_eq!(reopened.journal_mode().unwrap().to_ascii_lowercase(), "wal");
            let conv = reopened
                .get_conversation("c-wal")
                .unwrap()
                .expect("conversation must survive NO_CKPT_ON_CLOSE");
            assert_eq!(conv.turns.len(), 1);
            assert_eq!(conv.turns[0].status, TurnStatus::Completed);
            assert_eq!(conv.items.len(), 1);
            assert_eq!(
                conv.items[0].decode_content().unwrap(),
                ItemContent::Text {
                    markdown: "Persisted via WAL without exit checkpoint.".into(),
                    tainted_context: false,
                }
            );
            // Startup TRUNCATE checkpoint should have reclaimed the WAL file back to 0 bytes.
            let wal_len_after_open = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
            assert_eq!(
                wal_len_after_open, 0,
                "startup wal_checkpoint(TRUNCATE) must reclaim previous WAL frames"
            );
            reopened.shutdown().expect("second shutdown");
        }

        // Third open confirms main DB file holds all checkpointed frames cleanly.
        let verified = SqliteConversationStore::open(&db_path).expect("third open");
        let conv = verified.get_conversation("c-wal").unwrap().unwrap();
        assert_eq!(conv.items.len(), 1);
        verified.shutdown().unwrap();
    }

    #[test]
    fn configure_writer_pragmas_rejects_non_wal_on_file_backed_flag() {
        let mem = Connection::open_in_memory().unwrap();
        // Calling configure_writer_pragmas with is_file_backed = true on an in-memory DB
        // leaves journal_mode as "memory", which must fail the WAL verification check.
        let err = configure_writer_pragmas(&mem, true)
            .expect_err("file-backed WAL check must reject non-WAL journal_mode");
        assert!(
            matches!(err, StorageError::Backend(ref msg) if msg.contains("WAL")),
            "expected clear WAL Backend error, got {err:?}"
        );
        // With is_file_backed = false, in-memory succeeds cleanly.
        configure_writer_pragmas(&mem, false).expect("in-memory pragmas succeed");
    }

    #[test]
    fn m3_pr0_function_response_attachments_survive_24h_blob_gc_while_orphans_reclaim() {
        use std::time::{Duration, SystemTime};
        use furifuri_core::{BlobAttachment, BlobStore, ScreenCaptureMeta, ScreenRect};

        let dir = TempDir::new("tool-attachment-gc");
        let db_path = dir.path.join("furifuri.sqlite");
        let blobs = BlobStore::open(dir.path.join("blobs")).unwrap();

        let png_a = vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
            0, 0, 0, 4, 0, 0, 0, 4, 8, 6, 0, 0, 0, 0xaa,
        ];
        let png_b = vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
            0, 0, 0, 8, 0, 0, 0, 8, 8, 6, 0, 0, 0, 0xbb,
        ];
        let orphan_bytes = b"stale unreferenced draft blob".to_vec();

        let rec_a = blobs.put(&png_a, "image/png").unwrap();
        let rec_b = blobs.put(&png_b, "image/png").unwrap();
        let rec_orphan = blobs.put(&orphan_bytes, "application/octet-stream").unwrap();

        let store = SqliteConversationStore::open(&db_path).unwrap();
        store.create_conversation("c-att", "Attachments", 100).unwrap();
        store
            .start_turn(&sample_turn("t-att", "c-att", 0, TurnStatus::Running, 110))
            .unwrap();

        // Persist ONE FunctionResponse referencing TWO distinct blobs plus a duplicate of the first.
        let fr_item = ConversationItem::from_content(
            "fr-screen",
            "t-att",
            0,
            ItemRole::Tool,
            &ItemContent::FunctionResponse {
                call_id: "call-screen".into(),
                name: "capture_screen".into(),
                response: json!({"ok": true}),
                is_error: false,
                cancelled: false,
                tainted_context: true,
                attachments: vec![
                    BlobAttachment {
                        blob_id: rec_a.blob_id.clone(),
                        mime: "image/png".into(),
                        width: Some(4),
                        height: Some(4),
                        byte_len: rec_a.byte_len,
                        screen_capture: Some(ScreenCaptureMeta {
                            display_id: 1,
                            capture_rect: ScreenRect::new(0.0, 0.0, 1440.0, 900.0),
                            image_width_px: 1440,
                            image_height_px: 900,
                            scale_factor: 2.0,
                            target_window_id: Some(99),
                            captured_at_ms: 115,
                        }),
                    },
                    BlobAttachment {
                        blob_id: rec_b.blob_id.clone(),
                        mime: "image/png".into(),
                        width: Some(8),
                        height: Some(8),
                        byte_len: rec_b.byte_len,
                        screen_capture: None,
                    },
                    // Duplicate blob_id in the same item must deduplicate cleanly without error.
                    BlobAttachment {
                        blob_id: rec_a.blob_id.clone(),
                        mime: "image/png".into(),
                        width: Some(4),
                        height: Some(4),
                        byte_len: rec_a.byte_len,
                        screen_capture: None,
                    },
                ],
            },
            None,
            None,
            120,
        )
        .unwrap();
        store.append_item(&fr_item).unwrap();

        let referenced = store.list_referenced_blob_ids().unwrap();
        assert!(referenced.contains(&rec_a.blob_id));
        assert!(referenced.contains(&rec_b.blob_id));
        assert!(!referenced.contains(&rec_orphan.blob_id));

        // Simulate startup 24h BlobStore GC (matching `agent_host.rs` `BLOB_GC_STAGING_GRACE`)
        // at `now = SystemTime::now() + 25h`.
        let grace = Duration::from_secs(24 * 60 * 60);
        let future_now = SystemTime::now() + Duration::from_secs(25 * 60 * 60);
        let gc = blobs
            .gc_unreferenced(&referenced, grace, future_now)
            .unwrap();
        assert_eq!(gc.kept_referenced, 2);
        assert_eq!(gc.deleted_blobs, 1);
        assert_eq!(blobs.read_bytes(&rec_a.blob_id).unwrap(), png_a);
        assert_eq!(blobs.read_bytes(&rec_b.blob_id).unwrap(), png_b);
        assert!(blobs.get(&rec_orphan.blob_id).is_none());

        // Deleting the conversation cascades `blob_refs`, allowing subsequent GC to reclaim them.
        assert!(store.delete_conversation("c-att").unwrap());
        let referenced_after = store.list_referenced_blob_ids().unwrap();
        assert!(referenced_after.is_empty());
        let gc2 = blobs
            .gc_unreferenced(&referenced_after, grace, future_now)
            .unwrap();
        assert_eq!(gc2.deleted_blobs, 2);
        store.shutdown().unwrap();
    }

    #[test]
    fn m3_pr3_memories_crud_case_insensitive_upsert_tainted_and_clear() {
        let dir = TempDir::new("memories-crud");
        let db_path = dir.path.join("furifuri.sqlite");
        let store = SqliteConversationStore::open(&db_path).expect("open store");
        assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        assert!(store.list_memories().unwrap().is_empty());

        // 1. Insert clean & tainted memories with BiDi/control characters cleaned.
        let m1 = store
            .upsert_memory(
                "  Preferred\u{202E} Editor  ",
                "Uses Neovim\u{0007} daily",
                "preference",
                false,
                1_000,
            )
            .expect("insert m1");
        assert_eq!(m1.key, "Preferred Editor");
        assert_eq!(m1.content, "Uses Neovim daily");
        assert_eq!(m1.category, "preference");
        assert!(!m1.tainted);
        assert_eq!(m1.created_at_ms, 1_000);
        assert_eq!(m1.updated_at_ms, 1_000);

        let m2 = store
            .upsert_memory("project_stack", "Rust + NSH", "", true, 2_000)
            .expect("insert m2");
        assert_eq!(m2.category, DEFAULT_MEMORY_CATEGORY);
        assert!(m2.tainted);

        // 2. Case-insensitive upsert updates existing row in place, preserving id & created_at_ms.
        let m1_updated = store
            .upsert_memory(
                "preferred editor",
                "Switched to Zed",
                "workflow",
                true,
                3_000,
            )
            .expect("upsert m1");
        assert_eq!(m1_updated.id, m1.id);
        assert_eq!(m1_updated.created_at_ms, 1_000);
        assert_eq!(m1_updated.updated_at_ms, 3_000);
        assert_eq!(m1_updated.key, "preferred editor");
        assert_eq!(m1_updated.content, "Switched to Zed");
        assert_eq!(m1_updated.category, "workflow");
        assert!(m1_updated.tainted);

        // 3. List ordering is `updated_at_ms DESC`.
        let list = store.list_memories().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, m1.id);
        assert_eq!(list[1].id, m2.id);

        // 4. Lookup by id and case-insensitive key.
        assert_eq!(store.get_memory(&m1.id).unwrap(), Some(m1_updated.clone()));
        assert_eq!(
            store.get_memory("PREFERRED EDITOR").unwrap(),
            Some(m1_updated.clone())
        );

        // 5. Explicit `update_memory` clears tainted flag and detects duplicate key conflict.
        let cleaned = store
            .update_memory(
                &m1.id,
                "Editor Choice",
                "Zed with Vim mode",
                "preference",
                false,
                4_000,
            )
            .expect("update m1");
        assert_eq!(cleaned.id, m1.id);
        assert_eq!(cleaned.created_at_ms, 1_000);
        assert_eq!(cleaned.updated_at_ms, 4_000);
        assert!(!cleaned.tainted);

        let dup_err = store
            .update_memory(&m1.id, "PROJECT_STACK", "conflict", "note", false, 4_500)
            .expect_err("duplicate key must conflict");
        assert!(matches!(dup_err, StorageError::Conflict(_)));

        // 6. Field validation rejects empty or oversized inputs.
        assert!(matches!(
            store.upsert_memory(" \u{202E}\u{0000} ", "body", "note", false, 5_000),
            Err(StorageError::InvalidInput(_))
        ));
        assert!(matches!(
            store.upsert_memory(&"k".repeat(MAX_MEMORY_KEY_CHARS + 1), "body", "note", false, 5_000),
            Err(StorageError::InvalidInput(_))
        ));
        assert!(matches!(
            store.upsert_memory("k", &"c".repeat(MAX_MEMORY_CONTENT_CHARS + 1), "note", false, 5_000),
            Err(StorageError::InvalidInput(_))
        ));
        assert!(matches!(
            store.upsert_memory("k", "body", &"g".repeat(MAX_MEMORY_CATEGORY_CHARS + 1), false, 5_000),
            Err(StorageError::InvalidInput(_))
        ));

        // 7. Reopen persistence verification, delete by key/id, and clear.
        store.shutdown().unwrap();
        let reopened = SqliteConversationStore::open(&db_path).expect("reopen");
        assert_eq!(reopened.get_memory(&m1.id).unwrap(), Some(cleaned));
        assert_eq!(reopened.get_memory("project_stack").unwrap(), Some(m2.clone()));

        assert!(reopened.delete_memory("EDITOR CHOICE").unwrap());
        assert!(!reopened.delete_memory("EDITOR CHOICE").unwrap());
        assert_eq!(reopened.list_memories().unwrap().len(), 1);
        assert_eq!(reopened.clear_memories().unwrap(), 1);
        assert!(reopened.list_memories().unwrap().is_empty());
        reopened.shutdown().unwrap();
    }

    #[test]
    fn m3_pr3_memories_capacity_limit_and_idempotent_v1_migration() {
        let dir = TempDir::new("memories-v1-migrate");
        let db_path = dir.path.join("legacy-v1.sqlite");

        // Create a real legacy v1 database containing an existing conversation.
        {
            let conn = Connection::open(&db_path).expect("create raw v1 db");
            conn.execute_batch(SCHEMA_V1_SQL).unwrap();
            conn.pragma_update(None, "user_version", 1u32).unwrap();
            conn.execute(
                "INSERT INTO conversations (id, title, archived, created_at_ms, updated_at_ms)
                 VALUES ('c-legacy', 'Legacy Chat', 0, 100, 100)",
                [],
            )
            .unwrap();
        }

        // Opening via SqliteConversationStore idempotently migrates v1 -> v2 while preserving data.
        let store = SqliteConversationStore::open(&db_path).expect("migrate v1 -> v2");
        assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        assert!(store.get_conversation("c-legacy").unwrap().is_some());

        // Enforce MAX_MEMORIES capacity on insert while still allowing updates to existing keys.
        for i in 0..MAX_MEMORIES {
            store
                .upsert_memory(
                    &format!("key-{i:03}"),
                    &format!("fact-{i}"),
                    "note",
                    false,
                    1_000 + i as u64,
                )
                .unwrap();
        }
        assert_eq!(store.list_memories().unwrap().len(), MAX_MEMORIES);

        let cap_err = store
            .upsert_memory("key-overflow", "too many", "note", false, 9_999)
            .expect_err("exceeding MAX_MEMORIES must fail");
        assert!(matches!(cap_err, StorageError::Conflict(_)));

        // Updating an existing key at capacity still succeeds.
        let updated = store
            .upsert_memory("KEY-000", "updated at capacity", "preference", false, 10_000)
            .expect("updating existing key at capacity must succeed");
        assert_eq!(updated.content, "updated at capacity");
        assert_eq!(store.list_memories().unwrap().len(), MAX_MEMORIES);

        // Reopening migrated v2 DB is idempotent.
        store.shutdown().unwrap();
        let reopened = SqliteConversationStore::open(&db_path).expect("reopen migrated v2");
        assert_eq!(reopened.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        assert_eq!(reopened.list_memories().unwrap().len(), MAX_MEMORIES);
        reopened.shutdown().unwrap();
    }

    #[test]
    fn m3_pr3_required_1_queued_cancellable_memory_writes_and_deletes_do_not_mutate_db() {
        let dir = TempDir::new("memories-cancel-queue");
        let db_path = dir.path.join("furifuri.sqlite");
        let store = Arc::new(SqliteConversationStore::open(&db_path).expect("open store"));

        let existing = store
            .upsert_memory("existing_key", "original value", "note", false, 1_000)
            .expect("seed existing memory");

        // Pause the SQLite writer thread deterministically so subsequent memory commands sit in
        // the writer queue before their transactions start.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        {
            let guard = store.writer.lock().unwrap();
            guard
                .as_ref()
                .unwrap()
                .tx
                .send(WriteCommand::TestBarrier {
                    entered: entered_tx,
                    release: release_rx,
                })
                .unwrap();
        }
        entered_rx.recv().expect("writer thread entered test barrier");

        let cancel_insert = Arc::new(AtomicBool::new(false));
        let cancel_overwrite = Arc::new(AtomicBool::new(false));
        let cancel_delete = Arc::new(AtomicBool::new(false));

        let s1 = Arc::clone(&store);
        let c1: CancelCheck = {
            let flag = Arc::clone(&cancel_insert);
            Arc::new(move || flag.load(Ordering::Acquire))
        };
        let t_insert = thread::spawn(move || {
            s1.upsert_memory_cancellable("queued_new", "must not insert", "note", false, 2_000, c1)
        });

        let s2 = Arc::clone(&store);
        let c2: CancelCheck = {
            let flag = Arc::clone(&cancel_overwrite);
            Arc::new(move || flag.load(Ordering::Acquire))
        };
        let t_overwrite = thread::spawn(move || {
            s2.upsert_memory_cancellable(
                "existing_key",
                "must not overwrite",
                "preference",
                true,
                2_100,
                c2,
            )
        });

        let s3 = Arc::clone(&store);
        let c3: CancelCheck = {
            let flag = Arc::clone(&cancel_delete);
            Arc::new(move || flag.load(Ordering::Acquire))
        };
        let t_delete = thread::spawn(move || s3.delete_memory_cancellable("existing_key", c3));

        // Give worker threads a moment to enqueue their WriteCommands behind the barrier,
        // then trip all cancel flags BEFORE unblocking the writer thread.
        thread::sleep(std::time::Duration::from_millis(25));
        cancel_insert.store(true, Ordering::Release);
        cancel_overwrite.store(true, Ordering::Release);
        cancel_delete.store(true, Ordering::Release);

        release_tx.send(()).expect("release writer barrier");

        assert!(matches!(t_insert.join().unwrap(), Err(StorageError::Cancelled)));
        assert!(matches!(
            t_overwrite.join().unwrap(),
            Err(StorageError::Cancelled)
        ));
        assert!(matches!(t_delete.join().unwrap(), Err(StorageError::Cancelled)));

        // Verify SQLite memories table is completely untouched!
        assert_eq!(store.get_memory("queued_new").unwrap(), None);
        let after = store
            .get_memory("existing_key")
            .unwrap()
            .expect("existing memory must survive cancelled delete & overwrite");
        assert_eq!(after.id, existing.id);
        assert_eq!(after.content, "original value");
        assert_eq!(after.category, "note");
        assert!(!after.tainted);

        store.shutdown().unwrap();
    }

    #[test]
    fn m3_pr3_followup_1_overlong_lookup_and_delete_keys_never_prefix_match_128_char_key() {
        let store = SqliteConversationStore::open_in_memory().expect("open memory store");
        let max_key = "k".repeat(MAX_MEMORY_KEY_CHARS);
        let overlong_key = format!("{max_key}X");

        let saved = store
            .upsert_memory(&max_key, "exact 128-char fact", "note", false, 1_000)
            .expect("insert 128-char key");

        // Overlong key (129 chars) must NOT truncate to the 128-char prefix and hit `saved`!
        assert_eq!(store.get_memory(&overlong_key).unwrap(), None);
        assert!(!store.delete_memory(&overlong_key).unwrap());

        // Original 128-char key remains intact and still resolves by exact key.
        assert_eq!(store.get_memory(&max_key).unwrap(), Some(saved));
        store.shutdown().unwrap();
    }
}
