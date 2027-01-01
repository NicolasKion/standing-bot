//! SQLite storage for linked characters and the contacts the bot set on them.

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use serenity::model::id::{ChannelId, GuildId, MessageId, UserId};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteRow};
use sqlx::{Row, SqlitePool};

use crate::alerts::Announced;
use crate::telescope::{Connection, Grant, Permission};

/// How long a stored name is used before ESI is asked again.
const NAME_KEPT_SECS: i64 = 30 * 24 * 60 * 60;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS characters (
    character_id     INTEGER PRIMARY KEY,
    name             TEXT    NOT NULL,
    discord_user_id  INTEGER NOT NULL,
    refresh_token    TEXT    NOT NULL,
    unlink_requested INTEGER NOT NULL DEFAULT 0,
    reads_access_lists INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS managed_contacts (
    character_id      INTEGER NOT NULL REFERENCES characters (character_id) ON DELETE CASCADE,
    contact_id        INTEGER NOT NULL,
    previous_standing REAL,
    PRIMARY KEY (character_id, contact_id)
);
CREATE TABLE IF NOT EXISTS blue_contacts (
    contact_id INTEGER PRIMARY KEY,
    name       TEXT    NOT NULL,
    kind       TEXT    NOT NULL
);
CREATE TABLE IF NOT EXISTS login_alerts (
    character_id INTEGER PRIMARY KEY,
    channel_id   INTEGER NOT NULL,
    message_id   INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS names (
    id        INTEGER PRIMARY KEY,
    name      TEXT    NOT NULL,
    stored_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS telescope_grants (
    network_id   INTEGER NOT NULL,
    character_id INTEGER NOT NULL,
    access_id    INTEGER,
    permission   TEXT    NOT NULL,
    PRIMARY KEY (network_id, character_id)
);
";

pub struct Character {
    pub character_id: i64,
    pub name: String,
    pub discord_user_id: UserId,
    pub refresh_token: String,
    /// The owner asked to unlink; the row goes away once its contacts are cleaned up.
    pub unlink_requested: bool,
    /// The login granted the scope to read access lists.
    pub reads_access_lists: bool,
    /// Added by an admin without an EVE login. The others set it blue, but
    /// the bot cannot touch its contacts. Stored as an empty refresh token.
    pub manual: bool,
}

/// Where the bot was set up with `/setup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Home {
    pub guild_id: GuildId,
    /// Members who can see this channel form the standings network.
    pub channel_id: ChannelId,
}

/// The access list the network is checked against.
pub struct TrackedList {
    pub id: i64,
    pub name: String,
}

/// The message that told an owner their character's EVE login stopped working.
pub struct LoginAlert {
    pub character_id: i64,
    pub channel_id: ChannelId,
    pub message_id: MessageId,
}

impl Character {
    fn from_row(row: &SqliteRow) -> Result<Self> {
        let discord_user_id: i64 = row.try_get("discord_user_id")?;
        let refresh_token: String = row.try_get("refresh_token")?;
        Ok(Self {
            character_id: row.try_get("character_id")?,
            name: row.try_get("name")?,
            discord_user_id: UserId::new(discord_user_id.cast_unsigned()),
            manual: refresh_token.is_empty(),
            refresh_token,
            unlink_requested: row.try_get("unlink_requested")?,
            reads_access_lists: row.try_get("reads_access_lists")?,
        })
    }
}

/// A contact the bot put on a character, with the standing it had before.
///
/// `previous_standing` is `None` when the bot created the contact, so removing
/// it means deleting the contact instead of restoring a standing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ManagedContact {
    pub contact_id: i64,
    pub previous_standing: Option<f64>,
}

/// What kind of entity a blue contact is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlueKind {
    Corporation,
    Alliance,
}

impl BlueKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Corporation => "corporation",
            Self::Alliance => "alliance",
        }
    }

    fn parse(text: &str) -> Result<Self> {
        match text {
            "corporation" => Ok(Self::Corporation),
            "alliance" => Ok(Self::Alliance),
            other => anyhow::bail!("unknown blue contact kind {other}"),
        }
    }
}

/// A corporation or alliance every network character sets blue, added by an admin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlueContact {
    pub contact_id: i64,
    pub name: String,
    pub kind: BlueKind,
}

/// Whether a login lets the bot read the character's access lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessLists {
    Readable,
    Unreadable,
}

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
}

impl Store {
    pub async fn open(path: &Path) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true);
        // One connection keeps writes from the bot, the web server and the sync
        // from running into SQLITE_BUSY.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        sqlx::raw_sql(SCHEMA).execute(&pool).await?;
        Ok(Self { pool })
    }

    /// Links a character to a Discord user, replacing an earlier link.
    pub async fn upsert_character(
        &self,
        character_id: i64,
        name: &str,
        owner: UserId,
        refresh_token: &str,
        access_lists: AccessLists,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO characters
                 (character_id, name, discord_user_id, refresh_token, reads_access_lists)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT (character_id) DO UPDATE SET
                 name = excluded.name,
                 discord_user_id = excluded.discord_user_id,
                 refresh_token = excluded.refresh_token,
                 reads_access_lists = excluded.reads_access_lists,
                 unlink_requested = 0",
        )
        .bind(character_id)
        .bind(name)
        .bind(owner.get().cast_signed())
        .bind(refresh_token)
        .bind(access_lists == AccessLists::Readable)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn home(&self) -> Result<Option<Home>> {
        let guild = self.setting("guild_id").await?;
        let channel = self.setting("channel_id").await?;
        let ids = guild
            .and_then(|id| id.parse::<u64>().ok())
            .zip(channel.and_then(|id| id.parse::<u64>().ok()))
            .filter(|&(guild, channel)| guild != 0 && channel != 0);
        Ok(ids.map(|(guild, channel)| Home {
            guild_id: GuildId::new(guild),
            channel_id: ChannelId::new(channel),
        }))
    }

    pub async fn set_home(&self, home: Home) -> Result<()> {
        self.set_setting("guild_id", &home.guild_id.to_string())
            .await?;
        self.set_setting("channel_id", &home.channel_id.to_string())
            .await
    }

    /// Id of the pinned status message in the home channel.
    pub async fn status_message(&self) -> Result<Option<u64>> {
        let id = self.setting("status_message_id").await?;
        Ok(id.and_then(|id| id.parse().ok()).filter(|&id| id != 0))
    }

    pub async fn set_status_message(&self, id: u64) -> Result<()> {
        self.set_setting("status_message_id", &id.to_string()).await
    }

    /// Forgets the status message, so the next update posts a new one.
    pub async fn clear_status_message(&self) -> Result<()> {
        self.set_setting("status_message_id", "0").await
    }

    /// The channel kills and losses are posted in, if the feed is on.
    pub async fn feed_channel(&self) -> Result<Option<ChannelId>> {
        let id = self.setting("feed_channel_id").await?;
        Ok(id
            .and_then(|id| id.parse::<u64>().ok())
            .filter(|&id| id != 0)
            .map(ChannelId::new))
    }

    /// Sets the feed channel, or turns the feed off with `None`. Either way
    /// the feed starts over at the present.
    pub async fn set_feed_channel(&self, channel: Option<ChannelId>) -> Result<()> {
        let id = channel.map_or(0, ChannelId::get);
        self.set_setting("feed_channel_id", &id.to_string()).await?;
        self.set_setting("feed_sequence", "0").await
    }

    /// The last file of the killmail feed that was handled.
    pub async fn feed_sequence(&self) -> Result<Option<i64>> {
        let sequence = self.setting("feed_sequence").await?;
        Ok(sequence
            .and_then(|sequence| sequence.parse().ok())
            .filter(|&sequence| sequence != 0))
    }

    pub async fn set_feed_sequence(&self, sequence: i64) -> Result<()> {
        self.set_setting("feed_sequence", &sequence.to_string())
            .await
    }

    /// The stored names of `ids`. Names stored longer ago than
    /// [`NAME_KEPT_SECS`] are left out, so a renamed character is asked for again.
    pub async fn names(&self, ids: &[i64]) -> Result<HashMap<i64, String>> {
        let rows = sqlx::query(
            "SELECT id, name FROM names
             WHERE id IN (SELECT value FROM json_each(?))
               AND stored_at > unixepoch() - ?",
        )
        .bind(serde_json::to_string(ids)?)
        .bind(NAME_KEPT_SECS)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| Ok((row.try_get("id")?, row.try_get("name")?)))
            .collect()
    }

    pub async fn store_names(&self, names: &HashMap<i64, String>) -> Result<()> {
        for (id, name) in names {
            sqlx::query(
                "INSERT INTO names (id, name, stored_at) VALUES (?, ?, unixepoch())
                 ON CONFLICT (id) DO UPDATE
                 SET name = excluded.name, stored_at = excluded.stored_at",
            )
            .bind(id)
            .bind(name)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    /// Adds a character without an EVE login. Returns false if the character
    /// is already linked.
    pub async fn add_manual_character(
        &self,
        character_id: i64,
        name: &str,
        owner: UserId,
    ) -> Result<bool> {
        let result = sqlx::query(
            "INSERT OR IGNORE INTO characters
                 (character_id, name, discord_user_id, refresh_token)
             VALUES (?, ?, ?, '')",
        )
        .bind(character_id)
        .bind(name)
        .bind(owner.get().cast_signed())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn tracked_list(&self) -> Result<Option<TrackedList>> {
        let id = self.setting("access_list_id").await?;
        let name = self.setting("access_list_name").await?;
        Ok(id
            .and_then(|id| id.parse().ok())
            .zip(name)
            .map(|(id, name)| TrackedList { id, name }))
    }

    pub async fn set_tracked_list(&self, list: &TrackedList) -> Result<()> {
        self.set_setting("access_list_id", &list.id.to_string())
            .await?;
        self.set_setting("access_list_name", &list.name).await
    }

    /// The admin who gets pinged when the tracked access list needs a change.
    pub async fn acl_alert_user(&self) -> Result<Option<UserId>> {
        let id = self.setting("acl_alert_user_id").await?;
        Ok(id
            .and_then(|id| id.parse::<u64>().ok())
            .filter(|&id| id != 0)
            .map(UserId::new))
    }

    /// Sets who gets pinged, or stops the pings with `None`. A new admin is
    /// told about everything that is open.
    pub async fn set_acl_alert_user(&self, user: Option<UserId>) -> Result<()> {
        self.set_acl_announced(&Announced::default()).await?;
        let id = user.map_or(0, UserId::get);
        self.set_setting("acl_alert_user_id", &id.to_string()).await
    }

    /// The private thread the pings are posted in.
    pub async fn acl_alert_thread(&self) -> Result<Option<ChannelId>> {
        let id = self.setting("acl_alert_thread_id").await?;
        Ok(id
            .and_then(|id| id.parse::<u64>().ok())
            .filter(|&id| id != 0)
            .map(ChannelId::new))
    }

    pub async fn set_acl_alert_thread(&self, thread: Option<ChannelId>) -> Result<()> {
        let id = thread.map_or(0, ChannelId::get);
        self.set_setting("acl_alert_thread_id", &id.to_string())
            .await
    }

    /// The access list changes the admin was already pinged about.
    pub async fn acl_announced(&self) -> Result<Announced> {
        match self.setting("acl_announced").await? {
            Some(json) => Ok(serde_json::from_str(&json)?),
            None => Ok(Announced::default()),
        }
    }

    pub async fn set_acl_announced(&self, announced: &Announced) -> Result<()> {
        self.set_setting("acl_announced", &serde_json::to_string(announced)?)
            .await
    }

    async fn setting(&self, key: &'static str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT value FROM settings WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|row| row.try_get("value")).transpose()?)
    }

    async fn set_setting(&self, key: &'static str, value: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO settings (key, value) VALUES (?, ?)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn characters(&self) -> Result<Vec<Character>> {
        let rows = sqlx::query("SELECT * FROM characters ORDER BY character_id")
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(Character::from_row).collect()
    }

    pub async fn characters_of(&self, owner: UserId) -> Result<Vec<Character>> {
        let rows = sqlx::query(
            "SELECT * FROM characters
             WHERE discord_user_id = ? AND unlink_requested = 0
             ORDER BY name COLLATE NOCASE",
        )
        .bind(owner.get().cast_signed())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Character::from_row).collect()
    }

    /// Marks one of the owner's characters for removal. Returns false if they
    /// have no character with that name.
    pub async fn request_unlink(&self, owner: UserId, name: &str) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE characters SET unlink_requested = 1
             WHERE discord_user_id = ? AND name = ? COLLATE NOCASE",
        )
        .bind(owner.get().cast_signed())
        .bind(name.trim())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// The Discord user a linked character belongs to.
    pub async fn owner_of(&self, name: &str) -> Result<Option<UserId>> {
        let row = sqlx::query(
            "SELECT discord_user_id FROM characters
             WHERE name = ? COLLATE NOCASE AND unlink_requested = 0",
        )
        .bind(name.trim())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let id: i64 = row.try_get("discord_user_id")?;
        Ok(Some(UserId::new(id.cast_unsigned())))
    }

    /// Marks every character of a user for removal and returns how many.
    pub async fn request_unlink_all(&self, owner: UserId) -> Result<u64> {
        let result = sqlx::query(
            "UPDATE characters SET unlink_requested = 1
             WHERE discord_user_id = ? AND unlink_requested = 0",
        )
        .bind(owner.get().cast_signed())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    pub async fn set_refresh_token(&self, character_id: i64, refresh_token: &str) -> Result<()> {
        sqlx::query("UPDATE characters SET refresh_token = ? WHERE character_id = ?")
            .bind(refresh_token)
            .bind(character_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_character(&self, character_id: i64) -> Result<()> {
        sqlx::query("DELETE FROM characters WHERE character_id = ?")
            .bind(character_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn login_alerts(&self) -> Result<Vec<LoginAlert>> {
        let rows = sqlx::query("SELECT * FROM login_alerts")
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|row| {
                let channel: i64 = row.try_get("channel_id")?;
                let message: i64 = row.try_get("message_id")?;
                Ok(LoginAlert {
                    character_id: row.try_get("character_id")?,
                    channel_id: ChannelId::new(channel.cast_unsigned()),
                    message_id: MessageId::new(message.cast_unsigned()),
                })
            })
            .collect()
    }

    /// Remembers the alert of a character, replacing an earlier one.
    pub async fn set_login_alert(&self, alert: &LoginAlert) -> Result<()> {
        sqlx::query(
            "INSERT INTO login_alerts (character_id, channel_id, message_id) VALUES (?, ?, ?)
             ON CONFLICT (character_id) DO UPDATE
             SET channel_id = excluded.channel_id, message_id = excluded.message_id",
        )
        .bind(alert.character_id)
        .bind(alert.channel_id.get().cast_signed())
        .bind(alert.message_id.get().cast_signed())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_login_alert(&self, character_id: i64) -> Result<()> {
        sqlx::query("DELETE FROM login_alerts WHERE character_id = ?")
            .bind(character_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Contacts the bot manages on a character, keyed by contact id.
    pub async fn managed_contacts(&self, character_id: i64) -> Result<HashMap<i64, Option<f64>>> {
        let rows = sqlx::query(
            "SELECT contact_id, previous_standing FROM managed_contacts WHERE character_id = ?",
        )
        .bind(character_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get("contact_id")?,
                    row.try_get("previous_standing")?,
                ))
            })
            .collect()
    }

    pub async fn add_managed(&self, character_id: i64, contacts: &[ManagedContact]) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        for contact in contacts {
            sqlx::query(
                "INSERT OR IGNORE INTO managed_contacts (character_id, contact_id, previous_standing)
                 VALUES (?, ?, ?)",
            )
            .bind(character_id)
            .bind(contact.contact_id)
            .bind(contact.previous_standing)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn remove_managed(&self, character_id: i64, contact_ids: &[i64]) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        for contact_id in contact_ids {
            sqlx::query("DELETE FROM managed_contacts WHERE character_id = ? AND contact_id = ?")
                .bind(character_id)
                .bind(contact_id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// The Telescope network the bot is connected to.
    pub async fn telescope_connection(&self) -> Result<Option<Connection>> {
        let connection = self.setting("telescope_connection").await?;
        let Some(connection) = connection.filter(|json| !json.is_empty()) else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_str(&connection)?))
    }

    pub async fn set_telescope_connection(&self, connection: &Connection) -> Result<()> {
        self.set_setting("telescope_disconnect", "0").await?;
        self.set_setting("telescope_connection", &serde_json::to_string(connection)?)
            .await
    }

    /// Whether an admin asked to disconnect. The sync does it, so it cannot
    /// run into a sync that is giving access.
    pub async fn telescope_disconnect_requested(&self) -> Result<bool> {
        Ok(self.setting("telescope_disconnect").await?.as_deref() == Some("1"))
    }

    pub async fn request_telescope_disconnect(&self) -> Result<()> {
        self.set_setting("telescope_disconnect", "1").await
    }

    /// Forgets the connection and the access the bot gave through it.
    pub async fn clear_telescope_connection(&self, network_id: i64) -> Result<()> {
        sqlx::query("DELETE FROM telescope_grants WHERE network_id = ?")
            .bind(network_id)
            .execute(&self.pool)
            .await?;
        self.set_setting("telescope_connection", "").await?;
        self.set_setting("telescope_disconnect", "0").await
    }

    /// The role synced characters get in the Telescope network.
    pub async fn telescope_permission(&self) -> Result<Permission> {
        match self.setting("telescope_permission").await? {
            Some(permission) => Ok(permission.parse()?),
            None => Ok(Permission::default()),
        }
    }

    pub async fn set_telescope_permission(&self, permission: Permission) -> Result<()> {
        self.set_setting("telescope_permission", permission.as_str())
            .await
    }

    /// Access the bot granted in a Telescope network, keyed by character id.
    pub async fn telescope_grants(&self, network_id: i64) -> Result<HashMap<i64, Grant>> {
        let rows = sqlx::query(
            "SELECT character_id, access_id, permission FROM telescope_grants WHERE network_id = ?",
        )
        .bind(network_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                let grant = Grant {
                    access_id: row.try_get("access_id")?,
                    permission: row.try_get("permission")?,
                };
                Ok((row.try_get("character_id")?, grant))
            })
            .collect()
    }

    pub async fn set_telescope_grant(
        &self,
        network_id: i64,
        character_id: i64,
        grant: &Grant,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO telescope_grants (network_id, character_id, access_id, permission)
             VALUES (?, ?, ?, ?)
             ON CONFLICT (network_id, character_id) DO UPDATE
             SET access_id = excluded.access_id, permission = excluded.permission",
        )
        .bind(network_id)
        .bind(character_id)
        .bind(grant.access_id)
        .bind(&grant.permission)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn remove_telescope_grant(&self, network_id: i64, character_id: i64) -> Result<()> {
        sqlx::query("DELETE FROM telescope_grants WHERE network_id = ? AND character_id = ?")
            .bind(network_id)
            .bind(character_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn blue_contacts(&self) -> Result<Vec<BlueContact>> {
        let rows = sqlx::query("SELECT * FROM blue_contacts ORDER BY name COLLATE NOCASE")
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|row| {
                let kind: String = row.try_get("kind")?;
                Ok(BlueContact {
                    contact_id: row.try_get("contact_id")?,
                    name: row.try_get("name")?,
                    kind: BlueKind::parse(&kind)?,
                })
            })
            .collect()
    }

    /// Returns false if the contact is already on the list.
    pub async fn add_blue(&self, contact: &BlueContact) -> Result<bool> {
        let result = sqlx::query(
            "INSERT OR IGNORE INTO blue_contacts (contact_id, name, kind) VALUES (?, ?, ?)",
        )
        .bind(contact.contact_id)
        .bind(&contact.name)
        .bind(contact.kind.as_str())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Returns false if no blue contact has that name.
    pub async fn remove_blue(&self, name: &str) -> Result<bool> {
        let result = sqlx::query("DELETE FROM blue_contacts WHERE name = ? COLLATE NOCASE")
            .bind(name.trim())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stored_names_are_read_back_until_they_are_too_old() {
        let path = std::env::temp_dir().join(format!("standing-bot-{}.db", std::process::id()));
        let store = Store::open(&path).await.expect("database opens");
        let names = HashMap::from([(1, "Old".to_owned()), (2, "Vexor".to_owned())]);
        store.store_names(&names).await.expect("names are stored");
        sqlx::query("UPDATE names SET stored_at = 0 WHERE id = 1")
            .execute(&store.pool)
            .await
            .expect("row is aged");

        let read = store.names(&[1, 2, 3]).await.expect("names are read");

        let _ = std::fs::remove_file(&path);
        assert_eq!(read, HashMap::from([(2, "Vexor".to_owned())]));
    }
}
