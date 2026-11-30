use std::{collections::HashMap, io, path::Path, time::Duration};

use sqlx::{Connection, SqliteConnection};

use crate::{codex, storage};

#[derive(Clone)]
pub struct Binding {
    pub project: String,
    pub thread_id: String,
    pub label: String,
}

impl Binding {
    pub fn fingerprint(&self) -> crate::room::Secret {
        use ring::digest::{SHA256, digest};

        let mut key = [0; 32];
        key.copy_from_slice(digest(&SHA256, self.thread_id.as_bytes()).as_ref());
        key
    }

    pub async fn load(directory: &Path, room_id: &str) -> sqlx::Result<Option<Self>> {
        let mut db = open_bindings(directory).await?;
        Self::load_from(&mut db, room_id).await
    }

    pub async fn read_existing(directory: &Path, room_id: &str) -> sqlx::Result<Option<Self>> {
        let mut db = storage::read_only(&directory.join("agent-bindings.sqlite3")).await?;
        Self::load_from(&mut db, room_id).await
    }

    pub async fn saved_projects(directory: &Path) -> sqlx::Result<HashMap<String, String>> {
        let mut db = storage::read_only(&directory.join("agent-bindings.sqlite3")).await?;
        let projects =
            sqlx::query_as::<_, (String, String)>("SELECT room_id, project FROM agent_bindings")
                .fetch_all(&mut db)
                .await?;
        Ok(projects.into_iter().collect())
    }

    pub async fn save(&self, directory: &Path, room_id: &str) -> sqlx::Result<()> {
        let mut db = open_bindings(directory).await?;
        let mut transaction = db.begin().await?;
        self.write(&mut transaction, room_id).await?;
        sqlx::query("DELETE FROM agent_creation WHERE room_id = ?1")
            .bind(room_id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await
    }

    pub async fn rename_saved(directory: &Path, thread: &str, title: &str) -> sqlx::Result<()> {
        let mut db = open_bindings(directory).await?;
        sqlx::query("UPDATE agent_bindings SET label = ?1 WHERE thread_id = ?2")
            .bind(title)
            .bind(thread)
            .execute(&mut db)
            .await?;
        Ok(())
    }

    pub async fn is_bound(directory: &Path, thread: &str) -> sqlx::Result<bool> {
        let mut db = open_bindings(directory).await?;
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM agent_bindings WHERE thread_id = ?1)")
            .bind(thread)
            .fetch_one(&mut db)
            .await
    }

    pub async fn ensure(directory: &Path, room_id: &str, project: &Path) -> io::Result<Self> {
        Self::create(
            directory,
            room_id,
            project,
            None,
            codex::coordinator_name(project),
        )
        .await
    }

    pub async fn replace(
        &self,
        directory: &Path,
        room_id: &str,
        title: String,
    ) -> io::Result<Self> {
        Self::create(
            directory,
            room_id,
            Path::new(&self.project),
            Some(&self.thread_id),
            title,
        )
        .await
    }

    async fn create(
        directory: &Path,
        room_id: &str,
        project: &Path,
        replacing: Option<&str>,
        label: String,
    ) -> io::Result<Self> {
        let canonical = project.canonicalize()?;
        let to_store = project.to_string_lossy().into_owned();
        let mut db = open_bindings(directory).await.map_err(io::Error::other)?;
        if replacing.is_none()
            && let Some(saved) = Self::load_from(&mut db, room_id)
                .await
                .map_err(io::Error::other)?
            && saved.matches(&canonical)
        {
            return Ok(saved);
        }

        let mut codex = codex::AppServer::connect(project, Duration::from_secs(45))?;
        let mut transaction = db
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(io::Error::other)?;
        let saved = Self::load_from(&mut transaction, room_id)
            .await
            .map_err(io::Error::other)?;
        if let Some(expected) = replacing {
            if saved
                .as_ref()
                .is_none_or(|saved| saved.thread_id != expected)
            {
                return Err(io::Error::other("当前 Agent 已变更，请重新打开联调房间"));
            }
        } else if let Some(saved) = saved.filter(|saved| saved.matches(&canonical)) {
            return Ok(saved);
        }
        // Reserve before calling Codex so an interrupted request can't create a second session.
        let request = crate::room::random::<16>()?;
        let reserved = sqlx::query(
            "INSERT INTO agent_creation (room_id, request_id) VALUES (?1, ?2)
             ON CONFLICT(room_id) DO NOTHING",
        )
        .bind(room_id)
        .bind(request.as_slice())
        .execute(&mut *transaction)
        .await
        .map_err(io::Error::other)?;
        transaction.commit().await.map_err(io::Error::other)?;
        if reserved.rows_affected() == 0 {
            return Err(io::Error::other(
                "本轮已有创建请求。请稍后再试，或从「会话列表」恢复绑定。",
            ));
        }

        let thread_id = match codex.create_coordinator(project, &label) {
            Ok(id) => id,
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                clear_creation(&mut db, room_id, &request)
                    .await
                    .map_err(io::Error::other)?;
                return Err(error);
            }
            Err(error) => {
                return Err(io::Error::other(format!(
                    "创建回执待核实。可从「会话列表」恢复绑定。{error}"
                )));
            }
        };
        let saved = Self {
            project: to_store,
            thread_id,
            label,
        };
        let mut transaction = db.begin().await.map_err(io::Error::other)?;
        // A manual binding saved in another window can supersede this request.
        if !clear_creation(&mut transaction, room_id, &request)
            .await
            .map_err(io::Error::other)?
        {
            return Err(io::Error::other(
                "本轮绑定已在另一窗口更新，请重新打开会话面板",
            ));
        }
        saved
            .write(&mut transaction, room_id)
            .await
            .map_err(io::Error::other)?;
        transaction.commit().await.map_err(io::Error::other)?;
        Ok(saved)
    }

    fn matches(&self, canonical: &Path) -> bool {
        Path::new(&self.project)
            .canonicalize()
            .is_ok_and(|path| path == canonical)
    }

    async fn load_from(db: &mut SqliteConnection, room_id: &str) -> sqlx::Result<Option<Self>> {
        let saved: Option<(String, String, String)> = sqlx::query_as(
            "SELECT project, thread_id, label FROM agent_bindings WHERE room_id = ?1",
        )
        .bind(room_id)
        .fetch_optional(db)
        .await?;
        Ok(saved.map(|(project, thread_id, label)| Self {
            project,
            thread_id,
            label,
        }))
    }

    async fn write(&self, db: &mut SqliteConnection, room_id: &str) -> sqlx::Result<()> {
        if let Some(previous) = Self::load_from(db, room_id).await?
            && previous.thread_id != self.thread_id
        {
            if Path::new(&self.project)
                .canonicalize()
                .is_ok_and(|project| previous.matches(&project))
            {
                // A replacement that has not yet received a message inherits the last unread handoff.
                let inherited = previous.handoff_source(db, room_id).await?;
                let source = inherited.as_deref().unwrap_or(&previous.thread_id);
                if source != self.thread_id {
                    sqlx::query(
                        "INSERT INTO agent_handoffs (room_id, target_thread, source_thread) VALUES (?1, ?2, ?3)
                         ON CONFLICT(room_id) DO UPDATE SET target_thread = excluded.target_thread,
                            source_thread = excluded.source_thread",
                    )
                    .bind(room_id)
                    .bind(&self.thread_id)
                    .bind(source)
                    .execute(&mut *db)
                    .await?;
                } else {
                    previous.clear_handoff(db, room_id).await?;
                }
            } else {
                previous.clear_handoff(db, room_id).await?;
            }
        }
        sqlx::query(
            "INSERT INTO agent_bindings (room_id, project, thread_id, label) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(room_id) DO UPDATE SET
                project = excluded.project, thread_id = excluded.thread_id, label = excluded.label",
        )
        .bind(room_id)
        .bind(&self.project)
        .bind(&self.thread_id)
        .bind(&self.label)
        .execute(db)
        .await?;
        Ok(())
    }

    pub async fn pending_handoff(
        &self,
        directory: &Path,
        room_id: &str,
    ) -> sqlx::Result<Option<String>> {
        let mut db = storage::read_only(&directory.join("agent-bindings.sqlite3")).await?;
        self.handoff_source(&mut db, room_id).await
    }

    async fn handoff_source(
        &self,
        db: &mut SqliteConnection,
        room_id: &str,
    ) -> sqlx::Result<Option<String>> {
        sqlx::query_scalar(
            "SELECT source_thread FROM agent_handoffs WHERE room_id = ?1 AND target_thread = ?2",
        )
        .bind(room_id)
        .bind(&self.thread_id)
        .fetch_optional(db)
        .await
    }

    pub async fn complete_handoff(
        &self,
        directory: &Path,
        room_id: &str,
        source: &str,
    ) -> sqlx::Result<()> {
        let mut db = storage::connect(&directory.join("agent-bindings.sqlite3")).await?;
        sqlx::query("DELETE FROM agent_handoffs WHERE room_id = ?1 AND target_thread = ?2 AND source_thread = ?3")
            .bind(room_id)
            .bind(&self.thread_id)
            .bind(source)
            .execute(&mut db)
            .await?;
        Ok(())
    }

    async fn clear_handoff(&self, db: &mut SqliteConnection, room_id: &str) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM agent_handoffs WHERE room_id = ?1 AND target_thread = ?2")
            .bind(room_id)
            .bind(&self.thread_id)
            .execute(db)
            .await?;
        Ok(())
    }
}

async fn clear_creation(
    db: &mut SqliteConnection,
    room_id: &str,
    request: &[u8; 16],
) -> sqlx::Result<bool> {
    let result = sqlx::query("DELETE FROM agent_creation WHERE room_id = ?1 AND request_id = ?2")
        .bind(room_id)
        .bind(request.as_slice())
        .execute(db)
        .await?;
    Ok(result.rows_affected() != 0)
}

async fn open_bindings(directory: &Path) -> sqlx::Result<SqliteConnection> {
    let mut db = storage::connect(&directory.join("agent-bindings.sqlite3")).await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS agent_bindings (
            room_id TEXT PRIMARY KEY,
            project TEXT NOT NULL,
            thread_id TEXT NOT NULL,
            label TEXT NOT NULL
        )",
    )
    .execute(&mut db)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS agent_creation (
            room_id TEXT PRIMARY KEY,
            request_id BLOB NOT NULL
        )",
    )
    .execute(&mut db)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS agent_handoffs (
            room_id TEXT PRIMARY KEY, target_thread TEXT NOT NULL, source_thread TEXT NOT NULL
        )",
    )
    .execute(&mut db)
    .await?;
    Ok(db)
}
