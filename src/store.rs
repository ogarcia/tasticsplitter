use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteAutoVacuum, SqliteConnectOptions, SqlitePoolOptions};

/// SQLite state: the messages clients saw, so a client that was away
/// gets the ones it missed, and the cursor of each client identity.
pub struct Store {
    pool: SqlitePool,
    /// Where it is; backups are made next to it.
    path: PathBuf,
}

/// A message to store.
pub struct NewMessage<'a> {
    pub from_node: u32,
    pub to_node: u32,
    pub channel: u32,
    pub packet_id: u32,
    pub text: &'a str,
    /// The FromRadio exactly as clients saw it, replayed verbatim.
    pub frame: &'a [u8],
    /// Frontend port of the client that sent it through the proxy, so it
    /// is never replayed back to it. `None` for traffic from the radio.
    pub origin_port: Option<u16>,
}

/// Retention periods in days; 0 disables purging for that table.
#[derive(Debug, Clone, Copy)]
pub struct Retention {
    pub messages_days: u32,
    pub clients_days: u32,
    /// The panel's hourly figures.
    pub hours_days: u32,
}

/// What an hour (or a longer span, when added up) of traffic and radio
/// health came to. Measures are kept as a sum and a count, so spans add
/// up and the average is the sum over the count. A span with no row is
/// one the splitter was not running in.
#[derive(Debug, Clone, Default, PartialEq, sqlx::FromRow)]
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub struct HourRow {
    /// Unix time it starts at.
    pub start: i64,
    pub heard: i64,
    pub sent: i64,
    /// Battery percent, from the radio's device metrics (not on power).
    pub battery_sum: f64,
    pub battery_n: i64,
    /// Channel utilization percent.
    pub util_sum: f64,
    pub util_n: i64,
    /// Airtime the radio's own transmissions took, percent.
    pub air_sum: f64,
    pub air_n: i64,
}

/// A stored message, as the panel lists it.
#[derive(Debug, sqlx::FromRow)]
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub struct StoredMessage {
    pub id: i64,
    pub received_at: i64,
    pub from_node: i64,
    pub to_node: i64,
    pub channel: i64,
    pub packet_id: i64,
    pub text: String,
    pub origin_port: Option<i64>,
    /// The FromRadio it came in, as kept for the apps.
    pub frame: Vec<u8>,
}

/// A client identity (a frontend port) the database remembers.
#[derive(Debug, sqlx::FromRow)]
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub struct KnownClient {
    pub port: i64,
    pub last_seen_id: i64,
    pub last_connected_at: i64,
    /// Messages above its cursor it would get if it connected now.
    pub missed: i64,
}

/// What the database holds, for the panel.
#[derive(Debug)]
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub struct DbStats {
    /// Its size, in bytes, free pages included.
    pub size: i64,
    /// Bytes in pages freed and not given back yet.
    pub free: i64,
    pub messages: i64,
    /// Unix times the oldest and newest message arrived at.
    pub oldest: Option<i64>,
    pub newest: Option<i64>,
    pub clients: i64,
    /// Hours of figures kept, and the first of them.
    pub hours: i64,
    pub first_hour: Option<i64>,
}

#[derive(Debug, Default)]
pub struct PurgeStats {
    pub messages: u64,
    pub clients: u64,
    pub hours: u64,
}

impl Store {
    pub async fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        // Incremental auto-vacuum lets maintain() hand freed pages back to
        // the filesystem after purging, without a full VACUUM each time.
        let options = SqliteConnectOptions::new()
            .filename(path.as_ref())
            .create_if_missing(true)
            .auto_vacuum(SqliteAutoVacuum::Incremental);

        // Single connection on purpose: the core serializes all access.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .context("failed to open SQLite database")?;

        let store = Self {
            pool,
            path: path.as_ref().to_path_buf(),
        };
        store.migrate().await?;
        Ok(store)
    }

    async fn migrate(&self) -> Result<()> {
        // received_at is the local arrival time; the sender's clock can't
        // be trusted for retention.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                received_at INTEGER NOT NULL,
                from_node INTEGER NOT NULL,
                to_node INTEGER NOT NULL,
                channel INTEGER NOT NULL,
                packet_id INTEGER NOT NULL,
                text TEXT NOT NULL,
                frame BLOB NOT NULL,
                origin_port INTEGER
            )",
        )
        .execute(&self.pool)
        .await?;

        // Clients are identified by the frontend port they connect to.
        // last_seen_id is the highest messages.id the client has seen,
        // live or replayed; whatever is above it is delivered on reconnect.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS clients (
                port INTEGER PRIMARY KEY,
                last_seen_id INTEGER NOT NULL,
                last_connected_at INTEGER NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        // The panel's figures, an hour a row, written as the hour goes.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS hours (
                start INTEGER PRIMARY KEY,
                heard INTEGER NOT NULL,
                sent INTEGER NOT NULL,
                battery_sum REAL NOT NULL,
                battery_n INTEGER NOT NULL,
                util_sum REAL NOT NULL,
                util_n INTEGER NOT NULL,
                air_sum REAL NOT NULL,
                air_n INTEGER NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    // --- Hours ---

    /// Write these hours as they are now, over what was kept of them.
    #[cfg_attr(not(feature = "panel"), allow(dead_code))]
    pub async fn save_hours(&self, hours: &[HourRow]) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        for h in hours {
            sqlx::query(
                "INSERT INTO hours
                     (start, heard, sent, battery_sum, battery_n, util_sum, util_n, air_sum, air_n)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(start) DO UPDATE SET
                     heard = excluded.heard, sent = excluded.sent,
                     battery_sum = excluded.battery_sum, battery_n = excluded.battery_n,
                     util_sum = excluded.util_sum, util_n = excluded.util_n,
                     air_sum = excluded.air_sum, air_n = excluded.air_n",
            )
            .bind(h.start)
            .bind(h.heard)
            .bind(h.sent)
            .bind(h.battery_sum)
            .bind(h.battery_n)
            .bind(h.util_sum)
            .bind(h.util_n)
            .bind(h.air_sum)
            .bind(h.air_n)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// The hours kept from `since` (unix time) on, added up in spans of
    /// `step` seconds that start at multiples of it, shifted by `offset`
    /// seconds (a time zone's, for days that start at local midnight).
    /// Oldest first; spans with no hour kept are left out.
    #[cfg_attr(not(feature = "panel"), allow(dead_code))]
    pub async fn hours(&self, since: i64, step: i64, offset: i64) -> Result<Vec<HourRow>> {
        let step = step.max(3600);
        Ok(sqlx::query_as(
            "SELECT ((start + ?3) / ?2) * ?2 - ?3 AS start,
                    SUM(heard) AS heard, SUM(sent) AS sent,
                    SUM(battery_sum) AS battery_sum, SUM(battery_n) AS battery_n,
                    SUM(util_sum) AS util_sum, SUM(util_n) AS util_n,
                    SUM(air_sum) AS air_sum, SUM(air_n) AS air_n
             FROM hours WHERE start >= ?1
             GROUP BY 1 ORDER BY 1",
        )
        .bind(since)
        .bind(step)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?)
    }

    /// The first hour kept, if any.
    #[cfg_attr(not(feature = "panel"), allow(dead_code))]
    pub async fn first_hour(&self) -> Result<Option<i64>> {
        Ok(sqlx::query_scalar("SELECT MIN(start) FROM hours")
            .fetch_one(&self.pool)
            .await?)
    }

    // --- Messages ---

    pub async fn insert_message(&self, msg: &NewMessage<'_>) -> Result<i64> {
        let result = sqlx::query(
            "INSERT INTO messages
                 (received_at, from_node, to_node, channel, packet_id, text, frame, origin_port)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .bind(chrono::Utc::now().timestamp())
        .bind(i64::from(msg.from_node))
        .bind(i64::from(msg.to_node))
        .bind(i64::from(msg.channel))
        .bind(i64::from(msg.packet_id))
        .bind(msg.text)
        .bind(msg.frame)
        .bind(msg.origin_port.map(i64::from))
        .execute(&self.pool)
        .await?;
        Ok(result.last_insert_rowid())
    }

    /// Highest message id stored so far (0 when there are none).
    pub async fn message_head(&self) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM messages")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    /// Frames of the messages above `after` for the client on `port`,
    /// oldest first, leaving out those it sent itself.
    pub async fn missed_frames(&self, after: i64, port: u16) -> Result<Vec<(i64, Vec<u8>)>> {
        Ok(sqlx::query_as(
            "SELECT id, frame FROM messages
             WHERE id > ?1 AND (origin_port IS NULL OR origin_port != ?2)
             ORDER BY id",
        )
        .bind(after)
        .bind(i64::from(port))
        .fetch_all(&self.pool)
        .await?)
    }

    /// Up to `limit` messages below `before` (all when `None`), newest
    /// first.
    #[cfg_attr(not(feature = "panel"), allow(dead_code))]
    pub async fn recent_messages(
        &self,
        before: Option<i64>,
        limit: u32,
    ) -> Result<Vec<StoredMessage>> {
        Ok(sqlx::query_as(
            "SELECT id, received_at, from_node, to_node, channel, packet_id, text, origin_port, frame
             FROM messages WHERE id < ?1 ORDER BY id DESC LIMIT ?2",
        )
        .bind(before.unwrap_or(i64::MAX))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?)
    }

    // --- Clients ---

    /// Every client identity remembered, by port, with how many messages it
    /// has yet to get (not counting those it sent itself).
    #[cfg_attr(not(feature = "panel"), allow(dead_code))]
    pub async fn known_clients(&self) -> Result<Vec<KnownClient>> {
        Ok(sqlx::query_as(
            "SELECT c.port, c.last_seen_id, c.last_connected_at,
                    (SELECT COUNT(*) FROM messages m
                     WHERE m.id > c.last_seen_id
                       AND (m.origin_port IS NULL OR m.origin_port != c.port)) AS missed
             FROM clients c ORDER BY c.port",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Last message id seen by the client on `port`, `None` if new.
    pub async fn client_cursor(&self, port: u16) -> Result<Option<i64>> {
        Ok(
            sqlx::query_scalar("SELECT last_seen_id FROM clients WHERE port = ?1")
                .bind(i64::from(port))
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    /// Move a client's cursor forward to `seen_id`; never backwards, since
    /// two connections on the same port may report out of order.
    pub async fn advance_client_cursor(&self, port: u16, seen_id: i64) -> Result<()> {
        sqlx::query(
            "INSERT INTO clients (port, last_seen_id, last_connected_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (port) DO UPDATE SET
                 last_seen_id = MAX(last_seen_id, excluded.last_seen_id),
                 last_connected_at = excluded.last_connected_at",
        )
        .bind(i64::from(port))
        .bind(seen_id)
        .bind(chrono::Utc::now().timestamp())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // --- Maintenance ---

    #[cfg_attr(not(feature = "panel"), allow(dead_code))]
    pub async fn stats(&self) -> Result<DbStats> {
        let page_size: i64 = sqlx::query_scalar("PRAGMA page_size")
            .fetch_one(&self.pool)
            .await?;
        let pages: i64 = sqlx::query_scalar("PRAGMA page_count")
            .fetch_one(&self.pool)
            .await?;
        let free: i64 = sqlx::query_scalar("PRAGMA freelist_count")
            .fetch_one(&self.pool)
            .await?;
        let (messages, oldest, newest): (i64, Option<i64>, Option<i64>) =
            sqlx::query_as("SELECT COUNT(*), MIN(received_at), MAX(received_at) FROM messages")
                .fetch_one(&self.pool)
                .await?;
        let clients: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clients")
            .fetch_one(&self.pool)
            .await?;
        let (hours, first_hour): (i64, Option<i64>) =
            sqlx::query_as("SELECT COUNT(*), MIN(start) FROM hours")
                .fetch_one(&self.pool)
                .await?;
        Ok(DbStats {
            size: pages * page_size,
            free: free * page_size,
            messages,
            oldest,
            newest,
            clients,
            hours,
            first_hour,
        })
    }

    /// Delete the messages that arrived before `before` (unix time), or
    /// all of them; only a node's, if given: those it sent and those sent
    /// to it alone. Returns how many went.
    #[cfg_attr(not(feature = "panel"), allow(dead_code))]
    pub async fn delete_messages(&self, before: Option<i64>, node: Option<u32>) -> Result<u64> {
        Ok(sqlx::query(
            "DELETE FROM messages WHERE received_at < ?1
                AND (?2 IS NULL OR from_node = ?2 OR to_node = ?2)",
        )
        .bind(before.unwrap_or(i64::MAX))
        .bind(node.map(i64::from))
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    /// Forget a client identity: if it comes back it is treated as new.
    /// Returns whether there was one.
    #[cfg_attr(not(feature = "panel"), allow(dead_code))]
    pub async fn forget_client(&self, port: u16) -> Result<bool> {
        Ok(sqlx::query("DELETE FROM clients WHERE port = ?1")
            .bind(i64::from(port))
            .execute(&self.pool)
            .await?
            .rows_affected()
            > 0)
    }

    /// Rebuild the database, giving back all the space freed.
    #[cfg_attr(not(feature = "panel"), allow(dead_code))]
    pub async fn vacuum(&self) -> Result<()> {
        sqlx::query("VACUUM").execute(&self.pool).await?;
        Ok(())
    }

    /// A consistent copy of the whole database, as a file's bytes. It is
    /// written next to the database (or in the temporary directory for one
    /// in memory) and taken away once read.
    #[cfg_attr(not(feature = "panel"), allow(dead_code))]
    pub async fn backup(&self) -> Result<Vec<u8>> {
        let dir = self
            .path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map_or_else(std::env::temp_dir, Path::to_path_buf);
        let copy = dir.join(format!(
            "state.db.backup-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        sqlx::query("VACUUM INTO ?1")
            .bind(copy.to_string_lossy().into_owned())
            .execute(&self.pool)
            .await
            .context("failed to copy the database")?;
        let bytes = tokio::fs::read(&copy).await;
        let _ = tokio::fs::remove_file(&copy).await;
        Ok(bytes?)
    }

    /// Purge rows older than the given retention (in days; 0 keeps them
    /// forever) and give the freed space back.
    pub async fn maintain(&self, retention: &Retention) -> Result<PurgeStats> {
        let now = chrono::Utc::now().timestamp();
        let cutoff = |days: u32| now - i64::from(days) * 86_400;
        let mut stats = PurgeStats::default();

        if retention.messages_days > 0 {
            stats.messages = sqlx::query("DELETE FROM messages WHERE received_at < ?1")
                .bind(cutoff(retention.messages_days))
                .execute(&self.pool)
                .await?
                .rows_affected();
        }

        // A purged client that comes back is treated as new.
        if retention.clients_days > 0 {
            stats.clients = sqlx::query("DELETE FROM clients WHERE last_connected_at < ?1")
                .bind(cutoff(retention.clients_days))
                .execute(&self.pool)
                .await?
                .rows_affected();
        }

        if retention.hours_days > 0 {
            stats.hours = sqlx::query("DELETE FROM hours WHERE start < ?1")
                .bind(cutoff(retention.hours_days))
                .execute(&self.pool)
                .await?
                .rows_affected();
        }

        sqlx::query("PRAGMA incremental_vacuum")
            .execute(&self.pool)
            .await?;
        sqlx::query("PRAGMA optimize").execute(&self.pool).await?;

        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn open_memory() -> Store {
        Store::open(":memory:").await.unwrap()
    }

    fn message(text: &str, origin_port: Option<u16>) -> NewMessage<'_> {
        NewMessage {
            from_node: 1,
            to_node: 0xFFFF_FFFF,
            channel: 0,
            packet_id: 42,
            text,
            frame: text.as_bytes(),
            origin_port,
        }
    }

    #[tokio::test]
    async fn missed_frames_skip_own_messages() {
        let store = open_memory().await;
        let a = store.insert_message(&message("a", None)).await.unwrap();
        store
            .insert_message(&message("b", Some(4403)))
            .await
            .unwrap();
        let c = store
            .insert_message(&message("c", Some(4404)))
            .await
            .unwrap();

        let ids: Vec<i64> = store
            .missed_frames(0, 4403)
            .await
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, vec![a, c]);
        assert_eq!(store.missed_frames(c, 4403).await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn recent_messages_page_backwards() {
        let store = open_memory().await;
        let mut ids = Vec::new();
        for text in ["a", "b", "c"] {
            ids.push(store.insert_message(&message(text, None)).await.unwrap());
        }
        let page: Vec<String> = store
            .recent_messages(None, 2)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.text)
            .collect();
        assert_eq!(page, ["c", "b"]);
        let rest = store.recent_messages(Some(ids[1]), 2).await.unwrap();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].text, "a");
    }

    #[tokio::test]
    async fn known_clients_count_what_they_missed() {
        let store = open_memory().await;
        store.advance_client_cursor(4403, 0).await.unwrap();
        store.insert_message(&message("a", None)).await.unwrap();
        store
            .insert_message(&message("mine", Some(4403)))
            .await
            .unwrap();
        let clients = store.known_clients().await.unwrap();
        assert_eq!(clients.len(), 1);
        assert_eq!((clients[0].port, clients[0].missed), (4403, 1));
    }

    #[tokio::test]
    async fn maintenance_from_the_panel() {
        let store = open_memory().await;
        store.insert_message(&message("a", None)).await.unwrap();
        store.insert_message(&message("b", None)).await.unwrap();
        store.advance_client_cursor(4403, 2).await.unwrap();
        let stats = store.stats().await.unwrap();
        assert_eq!((stats.messages, stats.clients), (2, 1));
        assert!(stats.size > 0 && stats.oldest.is_some());

        // A backup is a SQLite database with the same messages.
        let copy = store.backup().await.unwrap();
        assert!(copy.starts_with(b"SQLite format 3\0"));

        // Nothing arrived before the epoch; everything before the end of time.
        assert_eq!(store.delete_messages(Some(0), None).await.unwrap(), 0);
        // A node's: what it sent and what was sent to it alone.
        let to_node_7 = NewMessage {
            to_node: 7,
            ..message("c", Some(4403))
        };
        store.insert_message(&to_node_7).await.unwrap();
        assert_eq!(store.delete_messages(None, Some(9)).await.unwrap(), 0);
        assert_eq!(store.delete_messages(None, Some(7)).await.unwrap(), 1);
        assert_eq!(store.delete_messages(None, None).await.unwrap(), 2);
        assert!(store.forget_client(4403).await.unwrap());
        assert!(!store.forget_client(4403).await.unwrap());
        store.vacuum().await.unwrap();
        let stats = store.stats().await.unwrap();
        assert_eq!((stats.messages, stats.clients, stats.free), (0, 0, 0));
    }

    #[tokio::test]
    async fn cursor_never_moves_back() {
        let store = open_memory().await;
        assert_eq!(store.client_cursor(4403).await.unwrap(), None);
        store.advance_client_cursor(4403, 5).await.unwrap();
        store.advance_client_cursor(4403, 3).await.unwrap();
        assert_eq!(store.client_cursor(4403).await.unwrap(), Some(5));
    }

    #[tokio::test]
    async fn hours_add_up_in_steps() {
        const H: i64 = 3600;
        let store = open_memory().await;
        let hour = |start, heard, battery: Option<f64>| HourRow {
            start,
            heard,
            battery_sum: battery.unwrap_or(0.0),
            battery_n: i64::from(battery.is_some()),
            ..Default::default()
        };
        store
            .save_hours(&[
                hour(0, 1, Some(90.0)),
                hour(H, 2, None),
                hour(2 * H, 3, Some(70.0)),
            ])
            .await
            .unwrap();
        // Written again as the hour goes: the last one counts.
        store
            .save_hours(&[hour(2 * H, 5, Some(70.0))])
            .await
            .unwrap();

        let hourly = store.hours(0, H, 0).await.unwrap();
        assert_eq!(
            hourly.iter().map(|h| h.heard).collect::<Vec<_>>(),
            [1, 2, 5]
        );
        let two = store.hours(0, 2 * H, 0).await.unwrap();
        assert_eq!(two.len(), 2);
        assert_eq!((two[0].start, two[0].heard, two[0].battery_n), (0, 3, 1));
        // Shifted an hour, the steps start an hour earlier.
        let shifted = store.hours(0, 2 * H, H).await.unwrap();
        assert_eq!(
            shifted
                .iter()
                .map(|h| (h.start, h.heard))
                .collect::<Vec<_>>(),
            [(-H, 1), (H, 7)]
        );
        assert_eq!(store.hours(H, H, 0).await.unwrap().len(), 2);
        assert_eq!(store.first_hour().await.unwrap(), Some(0));

        // Old enough to go, with a retention.
        let retention = Retention {
            messages_days: 0,
            clients_days: 0,
            hours_days: 1,
        };
        assert_eq!(store.maintain(&retention).await.unwrap().hours, 3);
        assert_eq!(store.first_hour().await.unwrap(), None);
    }
}
