//! A single outstanding intent per application. Confirmed rows remain the
//! before-image until the read-back and intent removal commit together.
use super::plan::{Inventory, Owned, Step};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

pub(super) struct Journal {
    db: Connection,
    app: String,
    pub(super) stop: Option<bot_core::ShutdownSignal>,
}

type Result<T> = std::result::Result<T, super::sync::Failure>;

impl Journal {
    pub(super) fn open(path: &Path, app: String) -> Result<Self> {
        let db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_millis(500))?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS qq_panels(
            app TEXT NOT NULL, marker TEXT NOT NULL, id TEXT NOT NULL, items TEXT NOT NULL,
            PRIMARY KEY(app,marker), UNIQUE(app,id));
            CREATE TABLE IF NOT EXISTS qq_panel_groups(
            app TEXT NOT NULL, marker TEXT NOT NULL, target TEXT NOT NULL, PRIMARY KEY(app,target),
            FOREIGN KEY(app,marker) REFERENCES qq_panels(app,marker) ON DELETE CASCADE);
            CREATE TABLE IF NOT EXISTS qq_panel_intents(app TEXT PRIMARY KEY, step TEXT NOT NULL, created_id TEXT);
            CREATE TABLE IF NOT EXISTS qq_panel_cleanup(app TEXT PRIMARY KEY, marker TEXT NOT NULL, original TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS qq_panel_moves(
            app TEXT NOT NULL,target TEXT NOT NULL,source TEXT NOT NULL,PRIMARY KEY(app,target));",
        )?;
        Ok(Self {
            db,
            app,
            stop: None,
        })
    }

    pub(super) fn lease(&self) -> Result<std::fs::File> {
        let path = self
            .db
            .path()
            .filter(|p| !p.is_empty())
            .ok_or(super::sync::Failure::Volatile)?;
        let name = format!(
            ".bkmqb-panel-{}.lock",
            crate::config::config_revision(self.app.as_bytes())
        );
        let lock = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(Path::new(path).with_file_name(name))
            .map_err(|_| super::sync::Failure::Conflict)?;
        fs2::FileExt::try_lock_exclusive(&lock).map_err(|_| super::sync::Failure::Conflict)?;
        Ok(lock)
    }

    pub(super) fn moves(&self) -> Result<std::collections::BTreeMap<String, super::Groups>> {
        let mut moves = std::collections::BTreeMap::<String, super::Groups>::new();
        let mut statement = self
            .db
            .prepare("SELECT source,target FROM qq_panel_moves WHERE app=?")?;
        let mut rows = statement.query([&self.app])?;
        while let Some(row) = rows.next()? {
            moves.entry(row.get(0)?).or_default().insert(row.get(1)?);
        }
        Ok(moves)
    }

    pub(super) fn idle(&self) -> Result<bool> {
        Ok(self.load()?.is_empty() && self.pending()?.is_none() && !self.has_moves()?)
    }

    fn has_moves(&self) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM qq_panel_moves WHERE app=?)",
            [&self.app],
            |r| r.get(0),
        )?)
    }

    pub(super) fn other_apps(&self) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM qq_panels WHERE app<>?1
                UNION ALL SELECT 1 FROM qq_panel_intents WHERE app<>?1
                UNION ALL SELECT 1 FROM qq_panel_moves WHERE app<>?1)",
            [&self.app],
            |r| r.get(0),
        )?)
    }

    pub(super) fn load(&self) -> Result<Inventory> {
        let mut inventory = Inventory::new();
        let mut query = self
            .db
            .prepare("SELECT marker,id,items FROM qq_panels WHERE app=?")?;
        let mut rows = query.query([&self.app])?;
        while let Some(row) = rows.next()? {
            let marker: String = row.get(0)?;
            let groups = self
                .db
                .prepare("SELECT target FROM qq_panel_groups WHERE app=? AND marker=?")?
                .query_map([&self.app, &marker], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            inventory.insert(
                marker,
                Owned {
                    id: row.get(1)?,
                    items: serde_json::from_str(&row.get::<_, String>(2)?)?,
                    groups,
                },
            );
        }
        Ok(inventory)
    }

    pub(super) fn pending(&self) -> Result<Option<Step>> {
        let json: Option<String> = self
            .db
            .query_row(
                "SELECT step FROM qq_panel_intents WHERE app=?",
                [&self.app],
                |r| r.get(0),
            )
            .optional()?;
        Ok(json.map(|s| serde_json::from_str(&s)).transpose()?)
    }

    pub(super) fn begin(&self, step: &Step) -> Result<()> {
        self.db.execute(
            "INSERT INTO qq_panel_intents(app,step) VALUES(?,?)",
            params![self.app, serde_json::to_string(step)?],
        )?;
        Ok(())
    }

    pub(super) async fn record_response(&mut self, id: Option<&str>) -> Result<()> {
        self.save_dispatch(true, id).await
    }

    pub(super) fn has_response(&self) -> Result<bool> {
        Ok(self.db.query_row("SELECT created_id IS NOT NULL OR coalesce(json_extract(step,'$.completed'),0) FROM qq_panel_intents WHERE app=?", [&self.app], |row| row.get(0))?)
    }

    pub(super) fn expected_id(&self) -> Result<Option<String>> {
        Ok(self.db.query_row(
            "SELECT created_id FROM qq_panel_intents WHERE app=?",
            [&self.app],
            |row| row.get(0),
        )?)
    }

    pub(super) fn settled(&self) -> Result<()> {
        self.db
            .execute("DELETE FROM qq_panel_moves WHERE app=?", [&self.app])?;
        Ok(())
    }

    pub(super) fn cleanup(&self) -> Result<Option<Step>> {
        let original: Option<String> = self
            .db
            .query_row(
                "SELECT original FROM qq_panel_cleanup WHERE app=?",
                [&self.app],
                |r| r.get(0),
            )
            .optional()?;
        Ok(original.map(|s| serde_json::from_str(&s)).transpose()?)
    }

    pub(super) async fn cancel_unsent(&mut self) -> Result<()> {
        self.save_dispatch(false, None).await
    }

    // Keep dispatch evidence and the leases through SQLite contention.
    // Retry only this database statement, never the remote operation.
    async fn save_dispatch(&mut self, sent: bool, id: Option<&str>) -> Result<()> {
        loop {
            let result = if sent {
                self.db.execute(
                    "UPDATE qq_panel_intents SET created_id=?,step=json_set(step,'$.completed',1) WHERE app=?",
                    params![id, self.app],
                )
            } else {
                self.db
                    .execute("DELETE FROM qq_panel_intents WHERE app=?", [&self.app])
            };
            match result {
                Err(e)
                    if matches!(
                        e.sqlite_error_code(),
                        Some(
                            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                        )
                    ) =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
                result => return result.map(|_| ()).map_err(Into::into),
            }
        }
    }

    pub(super) fn confirm(
        &mut self,
        marker: &str,
        panel: Option<&Owned>,
        orphan: bool,
        migrating: bool,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        // Keep original bindings through the gap between successful detach
        // and verified attach. Never restore revoked content on failure.
        let previous = tx
            .prepare("SELECT target FROM qq_panel_groups WHERE app=? AND marker=?")?
            .query_map(params![self.app, marker], |row| row.get(0))?
            .collect::<rusqlite::Result<super::Groups>>()?;
        let empty = super::Groups::new();
        let current = panel.map_or(&empty, |p| &p.groups);
        for group in previous.difference(current) {
            if migrating {
                tx.execute(
                    "INSERT OR IGNORE INTO qq_panel_moves VALUES(?,?,?)",
                    params![self.app, group, marker],
                )?;
            }
            tx.execute(
                "DELETE FROM qq_panel_groups WHERE app=? AND target=?",
                params![self.app, group],
            )?;
        }
        if let Some(panel) = panel {
            tx.execute(
                "INSERT INTO qq_panels VALUES(?,?,?,?) ON CONFLICT(app,marker)
                 DO UPDATE SET items=excluded.items WHERE items<>excluded.items",
                params![
                    self.app,
                    marker,
                    panel.id,
                    serde_json::to_string(&panel.items)?
                ],
            )?;
            if orphan {
                tx.execute(
                    "INSERT INTO qq_panel_cleanup SELECT app,?2,step FROM qq_panel_intents WHERE app=?1",
                    params![self.app, marker],
                )?;
            }
            for group in current.difference(&previous) {
                tx.execute(
                    "INSERT INTO qq_panel_groups VALUES(?,?,?)",
                    params![self.app, marker, group],
                )?;
                tx.execute(
                    "DELETE FROM qq_panel_moves WHERE app=? AND target=?",
                    params![self.app, group],
                )?;
            }
        } else {
            tx.execute(
                "DELETE FROM qq_panel_cleanup WHERE app=? AND marker=?",
                params![self.app, marker],
            )?;
            tx.execute(
                "DELETE FROM qq_panels WHERE app=? AND marker=?",
                params![self.app, marker],
            )?;
        }
        tx.execute("DELETE FROM qq_panel_intents WHERE app=?", [&self.app])?;
        tx.commit()?;
        Ok(())
    }
}
