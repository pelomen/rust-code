use anyhow::{anyhow, Result};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

use crate::ids;

/// SQLite access to the real OpenCode profile database
/// (%USERPROFILE%\.local\share\opencode\opencode.db). The schema mirrors
/// packages/core/src/credential/sql.ts and the drizzle migrations, so an
/// existing database is never reshaped: tables are only created when missing.
pub struct Db {
    conn: Connection,
    pub path: Option<PathBuf>,
}

pub fn profile_db_path() -> Result<PathBuf> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .ok_or_else(|| anyhow!("Could not resolve user profile directory"))?;
    Ok(PathBuf::from(home).join(".local/share/opencode/opencode.db"))
}

pub struct SessionFilter {
    pub order: String,
    pub search: Option<String>,
    pub parent_id: Option<String>,
    pub archived: Option<bool>,
    pub directory: Option<String>,
    pub project: Option<String>,
    pub limit: i64,
}

impl Default for SessionFilter {
    fn default() -> Self {
        Self {
            order: "desc".into(),
            search: None,
            parent_id: None,
            archived: None,
            directory: None,
            project: None,
            limit: 50,
        }
    }
}

impl Db {
    pub fn open_profile() -> Result<Self> {
        let path = profile_db_path()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        Self::open_path(path)
    }

    pub fn open_path(path: PathBuf) -> Result<Self> {
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_URI,
        )?;
        Self::finish(conn, Some(path))
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::finish(Connection::open_in_memory()?, None)
    }

    fn finish(conn: Connection, path: Option<PathBuf>) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        let _ = conn.execute_batch(
            "PRAGMA cache_size = -2000;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;",
        );
        if path.is_some() {
            let _ = conn.execute_batch("PRAGMA journal_mode = WAL;");
        }
        let db = Self { conn, path };
        db.ensure_schema()?;
        Ok(db)
    }

    fn ensure_schema(&self) -> Result<()> {
        self.conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS `credential` (
              `id` text PRIMARY KEY,
              `integration_id` text,
              `label` text NOT NULL,
              `value` text NOT NULL,
              `connector_id` text,
              `method_id` text,
              `active` integer,
              `time_created` integer NOT NULL,
              `time_updated` integer NOT NULL
            );
            CREATE TABLE IF NOT EXISTS `project` (
              `id` text PRIMARY KEY,
              `worktree` text NOT NULL,
              `vcs` text,
              `name` text,
              `icon_url` text,
              `icon_url_override` text,
              `icon_color` text,
              `time_created` integer NOT NULL,
              `time_updated` integer NOT NULL,
              `time_initialized` integer,
              `time_active` integer DEFAULT 0 NOT NULL,
              `time_archived` integer,
              `sandboxes` text NOT NULL,
              `commands` text
            );
            CREATE TABLE IF NOT EXISTS `session_v2` (
              `id` text PRIMARY KEY,
              `project_id` text NOT NULL,
              `workspace_id` text,
              `parent_id` text,
              `fork_session_id` text,
              `fork_boundary` text,
              `slug` text NOT NULL,
              `directory` text NOT NULL,
              `path` text,
              `title` text,
              `version` text NOT NULL,
              `share_url` text,
              `summary_additions` integer,
              `summary_deletions` integer,
              `summary_files` integer,
              `summary_diffs` text,
              `metadata` text,
              `cost` real DEFAULT 0 NOT NULL,
              `tokens_input` integer DEFAULT 0 NOT NULL,
              `tokens_output` integer DEFAULT 0 NOT NULL,
              `tokens_reasoning` integer DEFAULT 0 NOT NULL,
              `tokens_cache_read` integer DEFAULT 0 NOT NULL,
              `tokens_cache_write` integer DEFAULT 0 NOT NULL,
              `revert` text,
              `permission` text,
              `agent` text,
              `model` text,
              `time_created` integer NOT NULL,
              `time_updated` integer NOT NULL,
              `time_idle` integer,
              `time_viewed` integer,
              `idle_outcome` text,
              `time_compacting` integer,
              `time_archived` integer,
              `time_suspended` integer,
              `resume_attempts` integer DEFAULT 0 NOT NULL,
              `time_busy` integer
            );
            CREATE TABLE IF NOT EXISTS `session_message` (
              `id` text PRIMARY KEY,
              `session_id` text NOT NULL,
              `type` text NOT NULL,
              `seq` integer NOT NULL,
              `time_created` integer NOT NULL,
              `time_updated` integer NOT NULL,
              `data` text NOT NULL
            );
            CREATE UNIQUE INDEX IF NOT EXISTS `session_message_session_seq_idx` ON `session_message` (`session_id`, `seq`);
            CREATE INDEX IF NOT EXISTS `session_message_session_type_seq_idx` ON `session_message` (`session_id`, `type`, `seq`);
            "#,
        )?;
        Ok(())
    }

    // ---------- credentials ----------

    /// Rows written before v2.1 may keep key answers in `configuration`;
    /// decode them into `metadata` like CredentialLegacy.Value does.
    fn decode_legacy_value(raw: &str) -> Value {
        let mut value: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => json!({ "type": "key", "key": raw }),
        };
        if value.get("type").and_then(Value::as_str) == Some("key") {
            if let Some(configuration) = value.get("configuration").cloned() {
                value.as_object_mut().map(|o| o.remove("configuration"));
                let metadata = value.get("metadata").cloned().unwrap_or(json!({}));
                let mut merged = metadata.as_object().cloned().unwrap_or_default();
                if let Some(obj) = configuration.as_object() {
                    for (k, v) in obj {
                        merged.insert(k.clone(), v.clone());
                    }
                }
                value["metadata"] = Value::Object(merged);
            }
        }
        value
    }

    fn credential_row_to_entry(&self, id: String, integration: Option<String>, label: String, value: String, active: Option<i64>) -> Option<Value> {
        let integration_id = integration?;
        Some(json!({
            "id": id,
            "integrationID": integration_id,
            "label": label,
            "active": active == Some(1),
            "value": Self::decode_legacy_value(&value),
        }))
    }

    pub fn credentials_all(&self) -> Result<Vec<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, integration_id, label, value, active FROM credential ORDER BY active ASC, time_created ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, integration, label, value, active) = row?;
            if let Some(entry) = self.credential_row_to_entry(id, integration, label, value, active) {
                out.push(entry);
            }
        }
        Ok(out)
    }

    pub fn credential_get(&self, id: &str) -> Result<Option<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, integration_id, label, value, active FROM credential WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(params![id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))
        })?;
        match rows.next() {
            None => Ok(None),
            Some(row) => {
                let (id, integration, label, value, active) = row?;
                Ok(self.credential_row_to_entry(id, integration, label, value, active))
            }
        }
    }

    /// The selected credential of an integration, matching the drizzle
    /// ordering: active first, then newest.
    pub fn credential_active_for(&self, integration_id: &str) -> Result<Option<Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, integration_id, label, value, active FROM credential WHERE integration_id = ?1 \
             ORDER BY active DESC, time_created DESC, id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![integration_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))
        })?;
        match rows.next() {
            None => Ok(None),
            Some(row) => {
                let (id, integration, label, value, active) = row?;
                Ok(self.credential_row_to_entry(id, integration, label, value, active))
            }
        }
    }

    pub fn credential_create(&self, input: &Value) -> Result<Value> {
        let integration_id = input
            .get("integrationID")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("integrationID is required"))?;
        let value = input.get("value").ok_or_else(|| anyhow!("value is required"))?;
        let id = input
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("cred_{}", ids::ascending()));
        if self.credential_get(&id)?.is_some() {
            return Err(anyhow!("conflict: credential {id} already exists"));
        }
        let label = input.get("label").and_then(Value::as_str).unwrap_or("default");
        let now = ids::now_millis() as i64;
        let method_id = value.get("methodID").and_then(Value::as_str);

        let tx = self.conn.unchecked_transaction()?;
        let existing: i64 = tx.query_row(
            "SELECT COUNT(*) FROM credential WHERE integration_id = ?1",
            params![integration_id],
            |row| row.get(0),
        )?;
        let activate = input.get("activate").and_then(Value::as_bool).unwrap_or(true) || existing == 0;
        if activate {
            tx.execute(
                "UPDATE credential SET active = 0 WHERE integration_id = ?1",
                params![integration_id],
            )?;
        }
        tx.execute(
            "INSERT INTO credential (id, integration_id, label, value, connector_id, method_id, active, time_created, time_updated) \
             VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?7)",
            params![
                id,
                integration_id,
                label,
                serde_json::to_string(value)?,
                method_id,
                if activate { 1 } else { 0 },
                now
            ],
        )?;
        tx.commit()?;
        self.credential_get(&id)?
            .ok_or_else(|| anyhow!("credential disappeared after create"))
    }

    pub fn credential_update_label(&self, id: &str, label: &str) -> Result<bool> {
        let now = ids::now_millis() as i64;
        let changed = self.conn.execute(
            "UPDATE credential SET label = ?1, time_updated = ?2 WHERE id = ?3",
            params![label, now, id],
        )?;
        Ok(changed > 0)
    }

    pub fn credential_update_value(&self, id: &str, value: &Value) -> Result<bool> {
        let now = ids::now_millis() as i64;
        let method_id = value.get("methodID").and_then(Value::as_str);
        let changed = self.conn.execute(
            "UPDATE credential SET value = ?1, method_id = ?2, time_updated = ?3 WHERE id = ?4",
            params![serde_json::to_string(value)?, method_id, now, id],
        )?;
        Ok(changed > 0)
    }

    pub fn credential_activate(&self, id: &str) -> Result<bool> {
        let integration: Option<String> = self
            .conn
            .query_row("SELECT integration_id FROM credential WHERE id = ?1", params![id], |row| {
                row.get(0)
            })
            .ok();
        let Some(integration) = integration else { return Ok(false) };
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE credential SET active = 0 WHERE integration_id = ?1",
            params![integration],
        )?;
        tx.execute("UPDATE credential SET active = 1 WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(true)
    }

    pub fn credential_remove(&self, id: &str) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM credential WHERE id = ?1", params![id])? > 0)
    }

    // ---------- projects ----------

    fn project_row_to_info(
        id: String,
        worktree: String,
        vcs: Option<String>,
        name: Option<String>,
        icon_url: Option<String>,
        icon_override: Option<String>,
        icon_color: Option<String>,
        commands: Option<String>,
        time_created: i64,
        time_updated: i64,
        time_active: i64,
        time_archived: Option<i64>,
        sandboxes: String,
    ) -> Value {
        let mut info = json!({
            "id": id,
            "canonical": worktree,
            "time": {
                "created": time_created,
                "updated": time_updated,
                "active": time_active,
            },
            "sandboxes": serde_json::from_str::<Value>(&sandboxes).unwrap_or_else(|_| json!([])),
        });
        if let Some(vcs) = vcs {
            info["vcs"] = json!(vcs);
        }
        if let Some(name) = name {
            info["name"] = json!(name);
        }
        let mut icon = json!({});
        if let Some(url) = icon_url {
            icon["url"] = json!(url);
        }
        if let Some(ovr) = icon_override {
            icon["override"] = json!(ovr);
        }
        if let Some(color) = icon_color {
            icon["color"] = json!(color);
        }
        if icon.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
            info["icon"] = icon;
        }
        if let Some(commands) = commands.and_then(|c| serde_json::from_str::<Value>(&c).ok()) {
            if !commands.is_null() {
                info["commands"] = commands;
            }
        }
        if let Some(archived) = time_archived {
            info["time"]["archived"] = json!(archived);
        }
        info
    }

    pub fn projects(&self, include_archived: bool) -> Result<Vec<Value>> {
        let sql = if include_archived {
            "SELECT id, worktree, vcs, name, icon_url, icon_url_override, icon_color, commands, \
                    time_created, time_updated, time_active, time_archived, sandboxes \
             FROM project ORDER BY time_active DESC"
        } else {
            "SELECT id, worktree, vcs, name, icon_url, icon_url_override, icon_color, commands, \
                    time_created, time_updated, time_active, time_archived, sandboxes \
             FROM project WHERE time_archived IS NULL ORDER BY time_active DESC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |row| {
            Ok(Self::project_row_to_info(
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
                row.get(11)?,
                row.get(12)?,
            ))
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Finds the project whose worktree contains `directory` (longest match),
    /// registering a new project row when none does, like the real server's
    /// project bootstrap. Returns (projectID, projectDirectory).
    pub fn ensure_project(&self, directory: &str) -> Result<(String, String)> {
        let normalized = directory.replace('\\', "/");
        let projects = self.projects(false)?;
        let mut best: Option<(String, String)> = None;
        for project in &projects {
            let worktree = project["canonical"].as_str().unwrap_or("").replace('\\', "/");
            let matches = normalized == worktree
                || normalized.starts_with(&format!("{worktree}/"));
            if matches {
                let better = match &best {
                    None => true,
                    Some((_, best_dir)) => worktree.len() > best_dir.replace('\\', "/").len(),
                };
                if better {
                    best = Some((project["id"].as_str().unwrap_or("").to_string(), worktree));
                }
            }
        }
        if let Some(found) = best {
            return Ok(found);
        }
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(normalized.to_lowercase().as_bytes());
        let id: String = digest.iter().map(|b| format!("{b:02x}")).collect::<String>()[..40].to_string();
        let now = ids::now_millis() as i64;
        self.conn.execute(
            "INSERT OR IGNORE INTO project (id, worktree, time_created, time_updated, time_active, sandboxes) \
             VALUES (?1, ?2, ?3, ?3, ?3, '[]')",
            params![id, directory, now],
        )?;
        Ok((id, directory.to_string()))
    }

    // ---------- sessions ----------

    fn session_row_to_info(&self, row: &rusqlite::Row) -> rusqlite::Result<Value> {
        let id: String = row.get("id")?;
        let project_id: String = row.get("project_id")?;
        let parent_id: Option<String> = row.get("parent_id")?;
        let directory: String = row.get("directory")?;
        let title: Option<String> = row.get("title")?;
        let agent: Option<String> = row.get("agent")?;
        let model: Option<String> = row.get("model")?;
        let metadata: Option<String> = row.get("metadata")?;
        let cost: f64 = row.get("cost")?;
        let tokens_input: i64 = row.get("tokens_input")?;
        let tokens_output: i64 = row.get("tokens_output")?;
        let tokens_reasoning: i64 = row.get("tokens_reasoning")?;
        let tokens_cache_read: i64 = row.get("tokens_cache_read")?;
        let tokens_cache_write: i64 = row.get("tokens_cache_write")?;
        let time_created: i64 = row.get("time_created")?;
        let time_updated: i64 = row.get("time_updated")?;
        let time_busy: Option<i64> = row.get("time_busy")?;
        let time_idle: Option<i64> = row.get("time_idle")?;
        let time_viewed: Option<i64> = row.get("time_viewed")?;
        let time_archived: Option<i64> = row.get("time_archived")?;
        let idle_outcome: Option<String> = row.get("idle_outcome")?;

        let mut time = json!({ "created": time_created, "updated": time_updated });
        if let Some(v) = time_busy {
            time["busy"] = json!(v);
        }
        if let Some(v) = time_idle {
            time["idle"] = json!(v);
        }
        if let Some(v) = time_viewed {
            time["viewed"] = json!(v);
        }
        if let Some(v) = time_archived {
            time["archived"] = json!(v);
        }
        let mut info = json!({
            "id": id,
            "projectID": project_id,
            "cost": cost,
            "tokens": {
                "input": tokens_input,
                "output": tokens_output,
                "reasoning": tokens_reasoning,
                "cache": { "read": tokens_cache_read, "write": tokens_cache_write },
            },
            "time": time,
            "location": { "directory": directory },
        });
        if let Some(v) = parent_id {
            info["parentID"] = json!(v);
        }
        if let Some(v) = title {
            info["title"] = json!(v);
        }
        if let Some(v) = agent {
            info["agent"] = json!(v);
        }
        if let Some(v) = model {
            // Stored as "providerID/modelID"; emit a Model.Ref.
            if let Some((provider, rest)) = v.split_once('/') {
                let (model_id, variant) = match rest.split_once('#') {
                    Some((m, var)) => (m, Some(var)),
                    None => (rest, None),
                };
                let mut model_ref = json!({ "providerID": provider, "id": model_id });
                if let Some(variant) = variant {
                    model_ref["variant"] = json!(variant);
                }
                info["model"] = model_ref;
            }
        }
        if let Some(v) = idle_outcome {
            info["outcome"] = json!(v);
        }
        if let Some(raw) = metadata {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                if !parsed.is_null() {
                    info["metadata"] = parsed;
                }
            }
        }
        Ok(info)
    }

    const SESSION_COLUMNS: &'static str = "id, project_id, parent_id, directory, title, agent, model, metadata, \
        cost, tokens_input, tokens_output, tokens_reasoning, tokens_cache_read, tokens_cache_write, \
        time_created, time_updated, time_busy, time_idle, time_viewed, time_archived, idle_outcome";

    pub fn sessions(&self, filter: &SessionFilter) -> Result<Vec<Value>> {
        let mut sql = format!("SELECT {} FROM session_v2 WHERE 1=1", Self::SESSION_COLUMNS);
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        if let Some(archived) = filter.archived {
            sql.push_str(if archived {
                " AND time_archived IS NOT NULL"
            } else {
                " AND time_archived IS NULL"
            });
        }
        if let Some(parent) = &filter.parent_id {
            if parent == "null" {
                sql.push_str(" AND parent_id IS NULL");
            } else {
                args.push(Box::new(parent.clone()));
                sql.push_str(&format!(" AND parent_id = ?{}", args.len()));
            }
        }
        if let Some(search) = &filter.search {
            args.push(Box::new(format!("%{search}%")));
            sql.push_str(&format!(" AND title LIKE ?{}", args.len()));
        }
        if let Some(directory) = &filter.directory {
            args.push(Box::new(directory.clone()));
            sql.push_str(&format!(" AND directory = ?{}", args.len()));
        }
        if let Some(project) = &filter.project {
            args.push(Box::new(project.clone()));
            sql.push_str(&format!(" AND project_id = ?{}", args.len()));
        }
        sql.push_str(if filter.order == "asc" {
            " ORDER BY id ASC"
        } else {
            " ORDER BY id DESC"
        });
        sql.push_str(&format!(" LIMIT {}", filter.limit.max(1)));

        let mut stmt = self.conn.prepare(&sql)?;
        let refs: Vec<&dyn rusqlite::types::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        let rows = stmt.query_map(refs.as_slice(), |row| self.session_row_to_info(row))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn session_get(&self, id: &str) -> Result<Option<Value>> {
        let sql = format!("SELECT {} FROM session_v2 WHERE id = ?1", Self::SESSION_COLUMNS);
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query_map(params![id], |row| self.session_row_to_info(row))?;
        match rows.next() {
            None => Ok(None),
            Some(value) => Ok(Some(value?)),
        }
    }

    pub fn session_create(&self, input: &Value, directory: &str) -> Result<Value> {
        let (project_id, project_dir) = self.ensure_project(directory)?;
        let id = input
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("ses_{}", ids::descending()));
        if let Some(existing) = self.session_get(&id)? {
            return Ok(existing);
        }
        let title = input.get("title").and_then(Value::as_str);
        let parent_id = input.get("parentID").and_then(Value::as_str);
        let agent = input.get("agent").and_then(Value::as_str);
        let model = input.get("model").and_then(|m| {
            let provider = m.get("providerID").and_then(Value::as_str)?;
            let id = m.get("id").and_then(Value::as_str)?;
            let variant = m.get("variant").and_then(Value::as_str);
            Some(match variant {
                Some(v) => format!("{provider}/{id}#{v}"),
                None => format!("{provider}/{id}"),
            })
        });
        let metadata = input.get("metadata").map(|m| serde_json::to_string(m).unwrap_or_default());
        let slug = title
            .map(|t| {
                t.to_lowercase()
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                    .collect::<String>()
                    .trim_matches('-')
                    .to_string()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "new-session".to_string());
        let directory = if parent_id.is_some() { project_dir.clone() } else { directory.to_string() };
        let now = ids::now_millis() as i64;
        self.conn.execute(
            "INSERT INTO session_v2 (id, project_id, parent_id, slug, directory, title, version, metadata, agent, model, \
                cost, tokens_input, tokens_output, tokens_reasoning, tokens_cache_read, tokens_cache_write, \
                time_created, time_updated, resume_attempts) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, 0, 0, 0, 0, 0, ?11, ?11, 0)",
            params![
                id,
                project_id,
                parent_id,
                slug,
                directory,
                title,
                env!("CARGO_PKG_VERSION"),
                metadata,
                agent,
                model,
                now
            ],
        )?;
        self.session_get(&id)?
            .ok_or_else(|| anyhow!("session disappeared after create"))
    }

    pub fn session_update(&self, id: &str, updates: &Value) -> Result<bool> {
        let now = ids::now_millis() as i64;
        let mut changed = false;
        if let Some(title) = updates.get("title").and_then(Value::as_str) {
            changed |= self.conn.execute(
                "UPDATE session_v2 SET title = ?1, time_updated = ?2 WHERE id = ?3",
                params![title, now, id],
            )? > 0;
        }
        if let Some(metadata) = updates.get("metadata") {
            changed |= self.conn.execute(
                "UPDATE session_v2 SET metadata = ?1, time_updated = ?2 WHERE id = ?3",
                params![serde_json::to_string(metadata)?, now, id],
            )? > 0;
        }
        Ok(changed)
    }

    /// Deletes a session and its children, mirroring session.remove.
    pub fn session_remove(&self, id: &str) -> Result<bool> {
        let ids: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "WITH RECURSIVE sub(id) AS (VALUES(?1) UNION ALL SELECT s.id FROM session_v2 s JOIN sub ON s.parent_id = sub.id) SELECT id FROM sub",
            )?;
            let rows = stmt.query_map(params![id], |r| r.get::<_, String>(0))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        let deleted = self.conn.execute("DELETE FROM session_v2 WHERE parent_id = ?1", params![id])?;
        let deleted = deleted + self.conn.execute("DELETE FROM session_v2 WHERE id = ?1", params![id])?;
        for sid in &ids {
            let _ = self.conn.execute("DELETE FROM session_message WHERE session_id = ?1", params![sid]);
        }
        Ok(deleted > 0)
    }

    // ---------- session messages ----------

    /// Appends a PublicSessionMessage row; `data` is stored verbatim and must carry `id`/`type`/`time.created`.
    /// Returns the assigned seq.
    pub fn message_append(&self, session_id: &str, data: &Value) -> Result<i64> {
        let id = data
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("message data requires id"))?
            .to_string();
        let msg_type = data
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("message data requires type"))?
            .to_string();
        let created = data
            .get("time")
            .and_then(|t| t.get("created"))
            .and_then(Value::as_i64)
            .unwrap_or_else(|| ids::now_millis() as i64);
        let now = ids::now_millis() as i64;
        let seq: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM session_message WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?;
        self.conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(id) DO UPDATE SET data = excluded.data, time_updated = excluded.time_updated",
            params![id, session_id, msg_type, seq, created, now, serde_json::to_string(data)?],
        )?;
        self.conn
            .execute("UPDATE session_v2 SET time_updated = ?1 WHERE id = ?2", params![now, session_id])?;
        Ok(seq)
    }

    /// Rewrites a stored message payload in place (assistant rows during streaming).
    pub fn message_replace(&self, session_id: &str, message_id: &str, data: &Value) -> Result<bool> {
        let now = ids::now_millis() as i64;
        Ok(self.conn.execute(
            "UPDATE session_message SET data = ?1, time_updated = ?2 WHERE id = ?3 AND session_id = ?4",
            params![serde_json::to_string(data)?, now, message_id, session_id],
        )? > 0)
    }

    pub fn message_get(&self, session_id: &str, message_id: &str) -> Result<Option<Value>> {
        let mut stmt = self.conn.prepare("SELECT data FROM session_message WHERE session_id = ?1 AND id = ?2")?;
        let mut rows = stmt.query_map(params![session_id, message_id], |row| row.get::<_, String>(0))?;
        match rows.next() {
            None => Ok(None),
            Some(raw) => Ok(Some(serde_json::from_str(&raw?)?)),
        }
    }

    /// Latest messages in ascending order, capped to `limit` (mirrors GET /api/session/:id/message with order=asc
    /// returning the tail window). `types` filters by message type.
    pub fn message_list(&self, session_id: &str, limit: i64, types: &[String]) -> Result<Vec<Value>> {
        let mut sql = String::from("SELECT data FROM session_message WHERE session_id = ?1");
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(session_id.to_string())];
        if !types.is_empty() {
            sql.push_str(&format!(
                " AND type IN ({})",
                (1..=types.len()).map(|i| format!("?{}", i + 1)).collect::<Vec<_>>().join(",")
            ));
            for t in types {
                args.push(Box::new(t.clone()));
            }
        }
        let take = limit.max(1);
        sql.push_str(&format!(" ORDER BY seq DESC LIMIT {take}"));
        let mut stmt = self.conn.prepare(&sql)?;
        let refs: Vec<&dyn rusqlite::types::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        let rows = stmt.query_map(refs.as_slice(), |row| row.get::<_, String>(0))?;
        let mut out = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        out.reverse();
        out.iter_mut().map(|raw| serde_json::from_str(raw).map_err(Into::into)).collect()
    }

    pub fn message_max_seq(&self, session_id: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM session_message WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?)
    }

    /// Mirrors the projector writes at execution boundaries.
    pub fn session_activity(&self, session_id: &str, busy: Option<i64>, idle: Option<i64>) -> Result<()> {
        let now = ids::now_millis() as i64;
        if let Some(ms) = busy {
            self.conn.execute(
                "UPDATE session_v2 SET time_busy = ?1, time_updated = ?2, time_idle = NULL WHERE id = ?3",
                params![ms, now, session_id],
            )?;
        }
        if let Some(ms) = idle {
            self.conn.execute(
                "UPDATE session_v2 SET time_idle = ?1, time_updated = ?2 WHERE id = ?3",
                params![ms, now, session_id],
            )?;
        }
        Ok(())
    }

    pub fn session_record_usage(&self, session_id: &str, cost: f64, input: i64, output: i64, reasoning: i64, cache_read: i64) -> Result<()> {
        let now = ids::now_millis() as i64;
        self.conn.execute(
            "UPDATE session_v2 SET cost = cost + ?1, tokens_input = tokens_input + ?2, tokens_output = tokens_output + ?3, \
             tokens_reasoning = tokens_reasoning + ?4, tokens_cache_read = tokens_cache_read + ?5, time_updated = ?6 WHERE id = ?7",
            params![cost, input, output, reasoning, cache_read, now, session_id],
        )?;
        Ok(())
    }

    pub fn session_set_model(&self, session_id: &str, model: &Value, agent: Option<&str>) -> Result<()> {
        let now = ids::now_millis() as i64;
        let stored = match (
            model.get("providerID").and_then(Value::as_str),
            model.get("id").and_then(Value::as_str),
            model.get("variant").and_then(Value::as_str),
        ) {
            (Some(p), Some(i), Some(v)) => Some(format!("{p}/{i}#{v}")),
            (Some(p), Some(i), None) => Some(format!("{p}/{i}")),
            _ => None,
        };
        if let Some(stored) = stored {
            self.conn.execute(
                "UPDATE session_v2 SET model = ?1, time_updated = ?2 WHERE id = ?3",
                params![stored, now, session_id],
            )?;
        }
        if let Some(agent) = agent {
            self.conn.execute(
                "UPDATE session_v2 SET agent = ?1, time_updated = ?2 WHERE id = ?3",
                params![agent, now, session_id],
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Db {
        Db::open_in_memory().unwrap()
    }

    #[test]
    fn credential_roundtrip_and_activation() {
        let db = setup();
        let first = db
            .credential_create(&json!({
                "integrationID": "openai",
                "label": "OpenAI",
                "value": { "type": "oauth", "methodID": "chatgpt-browser", "refresh": "rt", "access": "at", "expires": 123, "metadata": { "accountID": "acct" } },
            }))
            .unwrap();
        // First credential of an integration is activated even without `activate`.
        assert_eq!(first["active"], json!(true));
        assert_eq!(first["value"]["methodID"], json!("chatgpt-browser"));

        let second = db
            .credential_create(&json!({
                "integrationID": "openai",
                "value": { "type": "key", "key": "sk-test" },
                "activate": false,
            }))
            .unwrap();
        // activate=false and the integration already has one: stays inactive.
        assert_eq!(second["active"], json!(false));
        let all = db.credentials_all().unwrap();
        assert_eq!(all.len(), 2);

        db.credential_activate(second["id"].as_str().unwrap()).unwrap();
        let all = db.credentials_all().unwrap();
        let actives: Vec<_> = all.iter().filter(|c| c["active"] == json!(true)).collect();
        assert_eq!(actives.len(), 1);
        assert_eq!(actives[0]["id"], second["id"]);

        assert!(db.credential_remove(second["id"].as_str().unwrap()).unwrap());
        assert_eq!(db.credentials_all().unwrap().len(), 1);
    }

    #[test]
    fn legacy_key_configuration_merges_into_metadata() {
        let db = setup();
        db.conn
            .execute(
                "INSERT INTO credential (id, integration_id, label, value, active, time_created, time_updated) \
                 VALUES ('cred_legacy', 'google', 'Google', ?1, 1, 1, 1)",
                params![r#"{"type":"key","key":"k","configuration":{"workspace":"w"},"metadata":{"a":1}}"#],
            )
            .unwrap();
        let entry = db.credential_get("cred_legacy").unwrap().unwrap();
        assert_eq!(entry["value"]["metadata"], json!({ "a": 1, "workspace": "w" }));
        assert!(entry["value"].get("configuration").is_none());
    }

    #[test]
    fn session_create_list_get_remove() {
        let db = setup();
        let created = db
            .session_create(&json!({ "title": "Hello World" }), "C:/work/demo")
            .unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        assert!(id.starts_with("ses_"));
        assert_eq!(created["title"], json!("Hello World"));
        assert_eq!(created["location"], json!({ "directory": "C:/work/demo" }));
        assert_eq!(created["tokens"], json!({ "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } }));

        // The project was registered for the directory.
        let (project_id, dir) = db.ensure_project("C:/work/demo/sub").unwrap();
        assert_eq!(project_id, created["projectID"].as_str().unwrap());
        assert_eq!(dir, "C:/work/demo");

        let listed = db.sessions(&SessionFilter::default()).unwrap();
        assert_eq!(listed.len(), 1);
        let found = db.session_get(&id).unwrap().unwrap();
        assert_eq!(found["id"], json!(id));

        db.session_create(&json!({ "parentID": id, "title": "Child" }), "C:/work/demo")
            .unwrap();
        let roots = db
            .sessions(&SessionFilter { parent_id: Some("null".into()), ..Default::default() })
            .unwrap();
        assert_eq!(roots.len(), 1);

        assert!(db.session_remove(&id).unwrap());
        assert_eq!(db.sessions(&SessionFilter::default()).unwrap().len(), 0);
    }
}
