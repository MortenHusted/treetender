use crate::model::*;
use fs2::FileExt;
use rusqlite::{Connection, OptionalExtension, params};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub fn default_state_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(path).join("treetender");
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(".").to_path_buf());
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/treetender")
    } else {
        home.join(".local/state/treetender")
    }
}

pub(crate) struct Registry {
    pub root: PathBuf,
    pub recovery_dir: PathBuf,
}
pub(crate) struct Guard {
    _file: File,
    pub db: Connection,
}
pub(crate) struct ApplyGuard {
    _file: File,
}

/// Whether `old` still names a live location other than `new`. An alias left at a
/// moved location resolves to `new`, so it does not count.
fn live_elsewhere(old: &Path, new: &Path) -> bool {
    old != new && old.exists() && old.canonicalize().ok().as_deref() != Some(new)
}

pub(crate) fn check_private_file(path: &Path, name: &str) -> Result<()> {
    if let Ok(m) = std::fs::symlink_metadata(path)
        && (!m.is_file()
            || m.file_type().is_symlink()
            || m.nlink() != 1
            || m.permissions().mode() & 0o077 != 0)
    {
        return Err(Error::new(
            "state_permissions",
            format!("{name} must be a private regular file (0600) with one link"),
        ));
    }
    Ok(())
}

/// Replaces a private state file in one rename, so a reader never sees half of it.
pub(crate) fn write_private_file(target: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    if let Ok(m) = std::fs::symlink_metadata(target)
        && (!m.is_file() || m.file_type().is_symlink())
    {
        return Err(Error::new(
            "state_permissions",
            format!("{name} must be a regular file, not a symlink"),
        ));
    }
    let tmp = target.with_file_name(format!(".{name}.tmp-{}", uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    let written = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&tmp, target));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(written?)
}

fn acquire_exclusive_lock(path: &Path, name: &str) -> Result<File> {
    check_private_file(path, name)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(file),
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::Interrupted =>
            {
                if std::time::Instant::now() >= deadline {
                    return Err(Error::new(
                        "registry_busy",
                        "another TreeTender operation holds the registry; retry after it completes",
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(error) => return Err(error.into()),
        }
    }
}
impl Registry {
    pub fn open(path: &Path) -> Result<Self> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_dir()
            || metadata.file_type().is_symlink()
            || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(Error::new(
                "state_permissions",
                "state directory must be a private directory (0700), not a symlink",
            ));
        }
        let root = path.canonicalize()?;
        let recovery = root.join("adapter-recovery");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&recovery)
            .or_else(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    Ok(())
                } else {
                    Err(e)
                }
            })?;
        let metadata = std::fs::symlink_metadata(&recovery)?;
        if !metadata.is_dir()
            || metadata.file_type().is_symlink()
            || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(Error::new(
                "state_permissions",
                "adapter recovery directory must be private and cannot be a symlink",
            ));
        }
        let registry = Self {
            root,
            recovery_dir: recovery,
        };
        let g = registry.lock()?;
        g.db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS metadata (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
            INSERT OR IGNORE INTO metadata VALUES ('generation', 0);
            CREATE TABLE IF NOT EXISTS repositories (id TEXT PRIMARY KEY, common_dir TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS workspaces (id TEXT PRIMARY KEY, body TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS declarations (workspace TEXT PRIMARY KEY, body TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS claims (target TEXT PRIMARY KEY, workspace TEXT NOT NULL, resource TEXT NOT NULL, body TEXT NOT NULL, UNIQUE(workspace,resource));
            CREATE TABLE IF NOT EXISTS ports (port INTEGER PRIMARY KEY, target TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS operations (sequence INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT UNIQUE NOT NULL, workspace TEXT NOT NULL, body TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS enrollments (common_dir TEXT PRIMARY KEY, body TEXT NOT NULL);")?;
        Ok(registry)
    }
    pub fn lock(&self) -> Result<Guard> {
        for name in [
            "registry.lock",
            "registry.sqlite3",
            "registry.sqlite3-wal",
            "registry.sqlite3-shm",
            "registry.sqlite3-journal",
        ] {
            check_private_file(&self.root.join(name), name)?;
        }
        let file = acquire_exclusive_lock(&self.root.join("registry.lock"), "registry.lock")?;
        let database = self.root.join("registry.sqlite3");
        if !database.exists() {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&database)?;
        }
        let db = Connection::open(database)?;
        db.busy_timeout(std::time::Duration::from_secs(30))?;
        db.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
        Ok(Guard { _file: file, db })
    }
    /// Serializes lifecycle `apply` runs without holding `registry.lock` across
    /// child-process execution, so concurrent `register` and read calls succeed.
    pub fn lock_apply(&self) -> Result<ApplyGuard> {
        let file = acquire_exclusive_lock(&self.root.join("apply.lock"), "apply.lock")?;
        Ok(ApplyGuard { _file: file })
    }
    /// Non-blocking check for whether an `apply` run currently holds `apply.lock`.
    pub fn apply_active(&self) -> Result<bool> {
        let path = self.root.join("apply.lock");
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
            Ok(_) => check_private_file(&path, "apply.lock")?,
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(false),
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::Interrupted =>
            {
                Ok(true)
            }
            Err(error) => Err(error.into()),
        }
    }
}
impl Guard {
    pub fn save_declarations(&self, w: &Workspace, m: &crate::manifest::Manifest) -> Result<()> {
        self.db.execute("INSERT INTO declarations VALUES (?,?) ON CONFLICT(workspace) DO UPDATE SET body=excluded.body",params![w.id,serde_json::to_string(m)?])?;
        self.bump()
    }
    pub fn declarations(&self, id: &str) -> Result<crate::manifest::Manifest> {
        let body: Option<String> = self
            .db
            .query_row(
                "SELECT body FROM declarations WHERE workspace=?",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(match body {
            Some(body) => serde_json::from_str(&body)?,
            None => crate::manifest::Manifest::default(),
        })
    }
    pub fn bump(&self) -> Result<()> {
        self.db.execute(
            "UPDATE metadata SET value=value+1 WHERE key='generation'",
            [],
        )?;
        Ok(())
    }
    pub fn workspaces(&self) -> Result<Vec<Workspace>> {
        let mut q = self.db.prepare("SELECT body FROM workspaces ORDER BY id")?;
        let rows = q.query_map([], |r| r.get::<_, String>(0))?;
        rows.map(|r| {
            let mut w: Workspace = serde_json::from_str(&r?)?;
            w.ports = self.leases(&w.id)?;
            Ok(w)
        })
        .collect()
    }
    /// A workspace's named port leases. Leases share the ports table with
    /// resource port claims, so each port has exactly one holder.
    pub fn leases(&self, workspace: &str) -> Result<std::collections::BTreeMap<String, u16>> {
        let prefix = format!("lease:{workspace}:");
        let mut q = self
            .db
            .prepare("SELECT target, port FROM ports WHERE substr(target, 1, ?1) = ?2")?;
        let rows = q.query_map(params![prefix.len() as i64, prefix], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, u16>(1)?))
        })?;
        rows.map(|r| {
            let (target, port) = r?;
            Ok((target[prefix.len()..].to_owned(), port))
        })
        .collect()
    }
    pub fn port_taken(&self, port: u16) -> Result<bool> {
        Ok(self
            .db
            .query_row("SELECT 1 FROM ports WHERE port=?", [port], |_| Ok(()))
            .optional()?
            .is_some())
    }
    pub fn lease(&self, target: &str, port: u16) -> Result<()> {
        if self.port_taken(port)? {
            return Err(Error::new(
                "port_conflict",
                format!("port {port} is already held"),
            ));
        }
        self.db
            .execute("INSERT INTO ports VALUES (?,?)", params![port, target])?;
        self.bump()
    }
    pub fn release(&self, target: &str) -> Result<()> {
        self.db
            .execute("DELETE FROM ports WHERE target=?", [target])?;
        self.bump()
    }
    pub fn resolve(&self, input: &Path) -> Result<Workspace> {
        let text = input.to_string_lossy();
        if let Some(w) = self.workspaces()?.into_iter().find(|w| w.id == text) {
            return Ok(w);
        }
        if !input.exists() {
            return Err(if uuid::Uuid::parse_str(&text).is_ok() {
                Error::new(
                    "unregistered",
                    format!(
                        "no workspace {text} is registered; `treetender --repo {text} history` shows what happened to it"
                    ),
                )
            } else {
                Error::new(
                    "checkout_not_found",
                    format!(
                        "{} does not exist; `treetender list` shows each registered workspace with its ID",
                        input.display()
                    ),
                )
            });
        }
        let discovery = crate::git::discover(input)?;
        self.current_workspace(&discovery)?.ok_or_else(|| {
            Error::new(
                "unregistered",
                "register this checkout first; relocated checkouts require register again",
            )
        })
    }
    pub fn current_workspace(&self, d: &crate::git::Discovery) -> Result<Option<Workspace>> {
        let id = crate::git::identity(&d.git_dir, false)?;
        let repository_id = crate::git::identity(&d.common_dir, false)?;
        Ok(self.workspaces()?.into_iter().find(|w| {
            Some(&w.id) == id.as_ref()
                && Some(&w.repository_id) == repository_id.as_ref()
                && w.git_dir == d.git_dir
                && w.common_dir == d.common_dir
                && w.path == d.path
        }))
    }
    pub fn save_workspace(&self, w: &Workspace) -> Result<()> {
        let previous: Option<String> = self
            .db
            .query_row(
                "SELECT common_dir FROM repositories WHERE id=?",
                [&w.repository_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(old) = previous
            && live_elsewhere(Path::new(&old), &w.common_dir)
        {
            return Err(Error::new(
                "identity_conflict",
                "repository marker also exists at another live location",
            ));
        }
        if let Some(old) = self.workspaces()?.into_iter().find(|old| old.id == w.id)
            && (old.repository_id != w.repository_id
                || live_elsewhere(&old.git_dir, &w.git_dir)
                || live_elsewhere(&old.path, &w.path))
        {
            return Err(Error::new(
                "identity_conflict",
                "workspace identity is already bound to another Git directory",
            ));
        }
        self.db.execute("INSERT INTO repositories VALUES (?,?) ON CONFLICT(id) DO UPDATE SET common_dir=excluded.common_dir", params![w.repository_id,w.common_dir.to_string_lossy()])?;
        self.db.execute(
            "INSERT INTO workspaces VALUES (?,?) ON CONFLICT(id) DO UPDATE SET body=excluded.body",
            params![w.id, serde_json::to_string(w)?],
        )?;
        self.bump()
    }
    /// Drops a workspace record and its declaration snapshot; its operation
    /// history stays under the ID.
    pub fn delete_workspace(&self, id: &str) -> Result<()> {
        self.db
            .execute("DELETE FROM declarations WHERE workspace=?", [id])?;
        self.db.execute("DELETE FROM workspaces WHERE id=?", [id])?;
        self.bump()
    }
    pub fn save_enrollment(&self, enrollment: &Enrollment) -> Result<()> {
        self.db.execute(
            "INSERT INTO enrollments VALUES (?,?) ON CONFLICT(common_dir) DO UPDATE SET body=excluded.body",
            params![
                enrollment.common_dir.to_string_lossy(),
                serde_json::to_string(enrollment)?
            ],
        )?;
        self.bump()
    }
    pub fn enrollment(&self, common_dir: &Path) -> Result<Option<Enrollment>> {
        let body: Option<String> = self
            .db
            .query_row(
                "SELECT body FROM enrollments WHERE common_dir=?",
                [common_dir.to_string_lossy()],
                |r| r.get(0),
            )
            .optional()?;
        body.map(|b| Ok(serde_json::from_str(&b)?)).transpose()
    }
    pub fn enrollments(&self) -> Result<Vec<Enrollment>> {
        let mut q = self
            .db
            .prepare("SELECT body FROM enrollments ORDER BY common_dir")?;
        let rows = q.query_map([], |r| r.get::<_, String>(0))?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }
    pub fn delete_enrollment(&self, common_dir: &Path) -> Result<bool> {
        let deleted = self.db.execute(
            "DELETE FROM enrollments WHERE common_dir=?",
            [common_dir.to_string_lossy()],
        )?;
        if deleted > 0 {
            self.bump()?;
        }
        Ok(deleted > 0)
    }
    pub fn claims(&self, workspace: Option<&str>) -> Result<Vec<Receipt>> {
        let mut q = self.db.prepare(
            "SELECT body FROM claims WHERE (?1 IS NULL OR workspace=?1) ORDER BY resource",
        )?;
        let rows = q.query_map([workspace], |r| r.get::<_, String>(0))?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }
    pub fn claim(&self, target: &str) -> Result<Option<Receipt>> {
        Ok(self.claims(None)?.into_iter().find(|c| c.target == target))
    }
    pub fn save_claim(&self, receipt: &Receipt) -> Result<()> {
        if let Some(other) = self.claim(&receipt.target)?
            && (other.workspace_id != receipt.workspace_id
                || other.resource_id != receipt.resource_id)
        {
            return Err(Error::new(
                "ownership_conflict",
                format!("{} is reserved by another allocation", receipt.target),
            ));
        }
        // A savepoint is atomic both alone and inside the registration transaction.
        self.db.execute_batch("SAVEPOINT save_claim")?;
        let result = (|| -> Result<()> {
            for port in &receipt.declaration.ports {
                let other: Option<String> = self
                    .db
                    .query_row("SELECT target FROM ports WHERE port=?", [port], |r| {
                        r.get(0)
                    })
                    .optional()?;
                if other.is_some_and(|t| t != receipt.target) {
                    return Err(Error::new(
                        "port_conflict",
                        format!("port {port} remains claimed, including while stopped"),
                    ));
                }
                self.db.execute(
                    "INSERT OR IGNORE INTO ports VALUES (?,?)",
                    params![port, receipt.target],
                )?;
            }
            self.db.execute("INSERT INTO claims VALUES (?,?,?,?) ON CONFLICT(target) DO UPDATE SET body=excluded.body", params![receipt.target,receipt.workspace_id,receipt.resource_id,serde_json::to_string(receipt)?])?;
            self.bump()?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.db.execute_batch("RELEASE save_claim")?;
                Ok(())
            }
            Err(e) => {
                self.db
                    .execute_batch("ROLLBACK TO save_claim; RELEASE save_claim")?;
                Err(e)
            }
        }
    }
    pub fn delete_claim(&self, target: &str) -> Result<()> {
        self.db.execute_batch("SAVEPOINT delete_claim")?;
        let result = (|| -> Result<()> {
            self.db
                .execute("DELETE FROM ports WHERE target=?", [target])?;
            self.db
                .execute("DELETE FROM claims WHERE target=?", [target])?;
            self.bump()
        })();
        match result {
            Ok(()) => {
                self.db.execute_batch("RELEASE delete_claim")?;
                Ok(())
            }
            Err(e) => {
                self.db
                    .execute_batch("ROLLBACK TO delete_claim; RELEASE delete_claim")?;
                Err(e)
            }
        }
    }
    pub fn save_operation(&self, op: &OperationRecord) -> Result<()> {
        self.db.execute("INSERT INTO operations(id,workspace,body) VALUES (?,?,?) ON CONFLICT(id) DO UPDATE SET body=excluded.body", params![op.id,op.workspace_id,serde_json::to_string(op)?])?;
        self.bump()
    }
    pub fn history(&self, id: &str, apply_active: bool) -> Result<Vec<OperationRecord>> {
        let active_sequence: Option<i64> = if apply_active {
            self.db
                .query_row("SELECT MAX(sequence) FROM operations", [], |r| r.get(0))
                .optional()?
                .flatten()
        } else {
            None
        };
        let mut q = self
            .db
            .prepare("SELECT sequence, body FROM operations WHERE workspace=? ORDER BY sequence")?;
        let rows = q.query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        rows.map(|r| {
            let (sequence, body) = r?;
            let mut record: OperationRecord = serde_json::from_str(&body)?;
            if record.state == "running" && active_sequence != Some(sequence) {
                record.state = "interrupted".into();
                for step in &mut record.steps {
                    if step.state == "intent" {
                        step.state = "uncertain".into();
                    }
                }
            }
            Ok(record)
        })
        .collect()
    }
}
