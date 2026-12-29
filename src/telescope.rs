//! Keeps the access list of a Telescope intel network in line with the
//! characters of the network.
//!
//! An admin connects the network once: the bot asks Telescope for a link,
//! the admin logs in there and picks the network, and the bot fetches a
//! token that only works for that network's access list.
//!
//! Only access the bot granted itself is changed or revoked. Rows someone
//! added in Telescope, the owner's included, are left alone.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::store::Store;

/// The role the characters get in the Telescope network.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Permission {
    /// Can read the network.
    Viewer,
    /// Can also add and edit entries.
    #[default]
    Member,
    /// Can also decide who has access.
    Manager,
}

impl Permission {
    pub const ALL: [Self; 3] = [Self::Viewer, Self::Member, Self::Manager];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Member => "member",
            Self::Manager => "manager",
        }
    }
}

impl std::str::FromStr for Permission {
    type Err = UnknownPermission;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|permission| permission.as_str() == text)
            .ok_or(UnknownPermission)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("expected viewer, member or manager")]
pub struct UnknownPermission;

/// The Telescope network the bot is connected to.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(Debug))]
pub struct Connection {
    /// Only works for the access list of this network.
    pub token: String,
    pub network_id: i64,
    pub network_name: String,
}

/// A request to connect that waits for an admin to approve it.
#[derive(Debug, Deserialize)]
pub struct ConnectRequest {
    /// Where the admin logs in and picks the network.
    pub url: String,
    /// Fetches the token once the admin has.
    code: String,
    /// Seconds until the request expires.
    expires_in: u64,
}

/// Telescope answered with an error status.
#[derive(Debug, thiserror::Error)]
#[error("Telescope answered {status}: {body}")]
struct Refused {
    status: StatusCode,
    body: String,
}

/// Whether the connection itself is no longer good: the token was revoked,
/// its pilot no longer manages the network, or the network is gone.
fn is_connection_lost(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Refused>().is_some_and(|refused| {
        matches!(
            refused.status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        )
    })
}

/// How often the bot asks whether the admin has approved.
const POLL_INTERVAL: Duration = Duration::from_secs(3);

/// Access the bot granted to a character.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    /// `None` until Telescope confirmed the grant. Stored before asking, so
    /// access is still revoked later if the answer got lost.
    pub access_id: Option<i64>,
    /// The permission the bot gave, to tell its own from one changed by hand.
    pub permission: String,
}

/// A row of the network's access list.
#[derive(Debug, Clone, Deserialize)]
struct Access {
    id: i64,
    accessible_type: String,
    accessible_id: i64,
    permission: String,
    is_owner: bool,
}

#[derive(Serialize)]
struct NewAccess<'a> {
    accessible_type: &'static str,
    accessible_id: i64,
    accessible_name: &'a str,
    permission: &'static str,
}

/// What has to change on the access list.
#[derive(Debug, Default, PartialEq)]
struct Plan {
    /// Characters to give access.
    grant: Vec<i64>,
    /// Granted access that is there but not stored as confirmed, as
    /// (character id, access id, permission).
    confirm: Vec<(i64, i64, String)>,
    /// Access to move to the configured permission, as (character id, access id).
    change: Vec<(i64, i64)>,
    /// Access to take away, as (character id, access id).
    revoke: Vec<(i64, i64)>,
    /// Grants to stop tracking: the row is gone or was replaced by hand.
    forget: Vec<i64>,
}

impl Plan {
    fn new(
        desired: &HashMap<i64, String>,
        grants: &HashMap<i64, Grant>,
        current: &[Access],
        permission: Permission,
    ) -> Self {
        let rows: HashMap<i64, &Access> = current
            .iter()
            .filter(|row| row.accessible_type == "character")
            .map(|row| (row.accessible_id, row))
            .collect();
        let mut plan = Self::default();

        for &id in desired.keys() {
            let Some(row) = rows.get(&id) else {
                plan.grant.push(id);
                continue;
            };
            let Some(grant) = grants.get(&id) else {
                continue;
            };
            if !is_ours(grant, row) {
                plan.forget.push(id);
                continue;
            }
            if row.permission == permission.as_str() {
                if grant.access_id.is_none() || grant.permission != row.permission {
                    plan.confirm.push((id, row.id, row.permission.clone()));
                }
            } else if row.permission == grant.permission {
                plan.change.push((id, row.id));
            } else if grant.access_id.is_none() {
                plan.confirm.push((id, row.id, grant.permission.clone()));
            }
        }

        for (&id, grant) in grants {
            if desired.contains_key(&id) {
                continue;
            }
            match rows.get(&id) {
                Some(row) if is_ours(grant, row) => plan.revoke.push((id, row.id)),
                _ => plan.forget.push(id),
            }
        }
        plan
    }
}

/// Whether the row is the one the bot created. A row that was deleted and
/// added again by hand has another id.
fn is_ours(grant: &Grant, row: &Access) -> bool {
    !row.is_owner && grant.access_id.is_none_or(|id| id == row.id)
}

pub struct Telescope {
    http: Client,
    /// Base URL, without a trailing slash.
    url: String,
}

impl Telescope {
    pub fn new(http: Client, url: String) -> Self {
        Self { http, url }
    }

    /// Asks for a link that connects the bot, shown there as `name`.
    pub async fn request_connection(&self, name: &str) -> Result<ConnectRequest> {
        let request = self
            .http
            .post(format!("{}/api/connections", self.url))
            .header("Accept", "application/json")
            .json(&serde_json::json!({ "name": name }));
        Ok(send(request).await?.json().await?)
    }

    /// Waits until the admin approved. `None` when the request expired.
    pub async fn wait_for_approval(&self, request: &ConnectRequest) -> Option<Connection> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(request.expires_in);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(POLL_INTERVAL).await;
            match self.fetch_token(&request.code).await {
                Ok(Some(connection)) => return Some(connection),
                Ok(None) => {}
                Err(error) => {
                    let gone = error
                        .downcast_ref::<Refused>()
                        .is_some_and(|refused| refused.status == StatusCode::GONE);
                    if gone {
                        return None;
                    }
                    // Telescope may be back before the request expires.
                    warn!("could not ask for the Telescope token: {error:#}");
                }
            }
        }
        None
    }

    /// The token, or `None` while the admin has not approved.
    async fn fetch_token(&self, code: &str) -> Result<Option<Connection>> {
        #[derive(Deserialize)]
        struct Approved {
            token: String,
            network: Network,
        }
        #[derive(Deserialize)]
        struct Network {
            id: i64,
            name: String,
        }
        let request = self
            .http
            .post(format!("{}/api/connections/token", self.url))
            .header("Accept", "application/json")
            .json(&serde_json::json!({ "code": code }));
        let response = send(request).await?;
        if response.status() == StatusCode::ACCEPTED {
            return Ok(None);
        }
        let approved: Approved = response.json().await?;
        Ok(Some(Connection {
            token: approved.token,
            network_id: approved.network.id,
            network_name: approved.network.name,
        }))
    }

    /// Takes away all access the bot gave and gives the token back. When the
    /// connection is already lost there is nothing left to do over there.
    pub async fn disconnect(&self, store: &Store, connection: &Connection) -> Result<()> {
        let cleaned = async {
            self.sync(store, connection, &HashMap::new()).await?;
            let request = self
                .http
                .delete(format!("{}/api/connections/token", self.url))
                .bearer_auth(&connection.token)
                .header("Accept", "application/json");
            send(request).await.context("revoking the token")?;
            Ok(())
        }
        .await;
        match cleaned {
            Err(error) if is_connection_lost(&error) => {
                warn!("Telescope no longer takes the token, access it gave stays: {error:#}");
            }
            other => other?,
        }
        store
            .clear_telescope_connection(connection.network_id)
            .await?;
        info!(
            "disconnected from Telescope network {}",
            connection.network_id
        );
        Ok(())
    }

    /// Gives every character in `desired` (id and name) access and takes it
    /// from the ones the bot added earlier that are no longer in there.
    pub async fn sync(
        &self,
        store: &Store,
        connection: &Connection,
        desired: &HashMap<i64, String>,
    ) -> Result<()> {
        let network = connection.network_id;
        let permission = store.telescope_permission().await?;
        let grants = store.telescope_grants(network).await?;
        let current: Vec<Access> = send(self.request(connection, Method::GET, ""))
            .await
            .context("reading the access list")?
            .json()
            .await
            .context("reading the access list")?;
        let plan = Plan::new(desired, &grants, &current, permission);

        // Taking access away comes first, so a failing grant cannot hold it up.
        for &(id, access_id) in &plan.revoke {
            self.revoke(connection, access_id)
                .await
                .with_context(|| format!("revoking the access of character {id}"))?;
            store.remove_telescope_grant(network, id).await?;
        }
        for &id in &plan.forget {
            store.remove_telescope_grant(network, id).await?;
        }
        for (id, access_id, permission) in &plan.confirm {
            let grant = Grant {
                access_id: Some(*access_id),
                permission: permission.clone(),
            };
            store.set_telescope_grant(network, *id, &grant).await?;
        }
        for &(id, access_id) in &plan.change {
            let body = serde_json::json!({ "permission": permission.as_str() });
            send(
                self.request(connection, Method::PUT, &format!("/{access_id}"))
                    .json(&body),
            )
            .await
            .with_context(|| format!("changing the permission of character {id}"))?;
            let grant = Grant {
                access_id: Some(access_id),
                permission: permission.as_str().to_owned(),
            };
            store.set_telescope_grant(network, id, &grant).await?;
        }
        for &id in &plan.grant {
            let mut grant = Grant {
                access_id: None,
                permission: permission.as_str().to_owned(),
            };
            store.set_telescope_grant(network, id, &grant).await?;
            let access = self
                .grant(connection, id, &desired[&id], permission)
                .await
                .with_context(|| format!("giving {} access", desired[&id]))?;
            grant.access_id = Some(access.id);
            store.set_telescope_grant(network, id, &grant).await?;
        }

        if !(plan.grant.is_empty() && plan.change.is_empty() && plan.revoke.is_empty()) {
            info!(
                "synced Telescope network {network}: {} added, {} changed, {} removed",
                plan.grant.len(),
                plan.change.len(),
                plan.revoke.len()
            );
        }
        Ok(())
    }

    async fn grant(
        &self,
        connection: &Connection,
        character_id: i64,
        name: &str,
        permission: Permission,
    ) -> Result<Access> {
        let body = NewAccess {
            accessible_type: "character",
            accessible_id: character_id,
            accessible_name: name,
            permission: permission.as_str(),
        };
        let response = send(self.request(connection, Method::POST, "").json(&body)).await?;
        Ok(response.json().await?)
    }

    async fn revoke(&self, connection: &Connection, access_id: i64) -> Result<()> {
        let request = self.request(connection, Method::DELETE, &format!("/{access_id}"));
        let response = request.send().await?;
        // Someone else removed it since the list was read.
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        check(response).await?;
        Ok(())
    }

    /// A request to the network's access list, `path` below it.
    fn request(&self, connection: &Connection, method: Method, path: &str) -> RequestBuilder {
        let url = format!(
            "{}/api/networks/{}/access{path}",
            self.url, connection.network_id
        );
        self.http
            .request(method, url)
            .bearer_auth(&connection.token)
            .header("Accept", "application/json")
    }
}

async fn send(request: RequestBuilder) -> Result<Response> {
    check(request.send().await?).await
}

async fn check(response: Response) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().await.unwrap_or_default();
    Err(Refused { status, body }.into())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::{Path, State};
    use axum::routing::{delete, get};
    use axum::{Json, Router};
    use serde_json::{Value, json};

    use super::*;

    fn desired(ids: &[i64]) -> HashMap<i64, String> {
        ids.iter().map(|&id| (id, format!("Pilot {id}"))).collect()
    }

    fn granted(access_id: Option<i64>, permission: &str) -> Grant {
        Grant {
            access_id,
            permission: permission.to_owned(),
        }
    }

    fn row(id: i64, character_id: i64, permission: &str) -> Access {
        Access {
            id,
            accessible_type: "character".to_owned(),
            accessible_id: character_id,
            permission: permission.to_owned(),
            is_owner: false,
        }
    }

    fn plan(wanted: &[i64], grants: &[(i64, Grant)], current: &[Access]) -> Plan {
        let grants = grants.iter().cloned().collect();
        Plan::new(&desired(wanted), &grants, current, Permission::Member)
    }

    #[test]
    fn a_new_character_gets_access_and_a_leaver_loses_it() {
        let plan = plan(
            &[1],
            &[(2, granted(Some(20), "member"))],
            &[row(20, 2, "member")],
        );
        assert_eq!(plan.grant, [1]);
        assert_eq!(plan.revoke, [(2, 20)]);
    }

    #[test]
    fn access_added_by_hand_is_left_alone() {
        let rows = [row(10, 1, "viewer"), row(20, 2, "manager")];
        assert_eq!(plan(&[1], &[], &rows), Plan::default());
    }

    #[test]
    fn access_replaced_by_hand_is_no_longer_ours() {
        let grants = [
            (1, granted(Some(10), "member")),
            (2, granted(Some(20), "member")),
        ];
        let rows = [row(11, 1, "member"), row(21, 2, "member")];
        let mut plan = plan(&[1], &grants, &rows);
        plan.forget.sort_unstable();
        assert_eq!(plan.forget, [1, 2]);
        assert!(plan.revoke.is_empty() && plan.grant.is_empty());
    }

    #[test]
    fn the_owner_is_never_revoked() {
        let mut owner = row(10, 1, "manager");
        owner.is_owner = true;
        let plan = plan(&[], &[(1, granted(None, "member"))], &[owner]);
        assert!(plan.revoke.is_empty());
        assert_eq!(plan.forget, [1]);
    }

    #[test]
    fn a_promotion_by_hand_stays_until_the_character_leaves() {
        let grants = [(1, granted(Some(10), "member"))];
        let rows = [row(10, 1, "manager")];
        assert_eq!(plan(&[1], &grants, &rows), Plan::default());
        assert_eq!(plan(&[], &grants, &rows).revoke, [(1, 10)]);
    }

    #[test]
    fn a_new_permission_setting_reaches_earlier_grants() {
        let grants = [(1, granted(Some(10), "viewer"))];
        assert_eq!(
            plan(&[1], &grants, &[row(10, 1, "viewer")]).change,
            [(1, 10)]
        );
    }

    #[test]
    fn a_grant_whose_answer_got_lost_is_still_revoked() {
        let grants = [(1, granted(None, "member"))];
        let rows = [row(10, 1, "member")];
        assert_eq!(
            plan(&[1], &grants, &rows).confirm,
            [(1, 10, "member".to_owned())]
        );
        assert_eq!(plan(&[], &grants, &rows).revoke, [(1, 10)]);
    }

    #[test]
    fn a_corporation_row_does_not_count_as_the_character() {
        let mut corporation = row(10, 1, "member");
        corporation.accessible_type = "corporation".to_owned();
        assert_eq!(plan(&[1], &[], &[corporation]).grant, [1]);
    }

    type Rows = Arc<Mutex<Vec<Value>>>;

    /// Telescope's access routes for network 7.
    async fn serve(rows: Rows) -> String {
        async fn list(State(rows): State<Rows>) -> Json<Vec<Value>> {
            Json(rows.lock().unwrap().clone())
        }
        async fn add(State(rows): State<Rows>, Json(body): Json<Value>) -> Json<Value> {
            let row = json!({
                "id": body["accessible_id"].as_i64().unwrap() * 10,
                "accessible_type": body["accessible_type"],
                "accessible_id": body["accessible_id"],
                "permission": body["permission"],
                "is_owner": false,
                "expires_at": null,
                "entity": null,
            });
            rows.lock().unwrap().push(row.clone());
            Json(row)
        }
        async fn remove(State(rows): State<Rows>, Path(id): Path<i64>) {
            rows.lock().unwrap().retain(|row| row["id"] != id);
        }
        async fn change(State(rows): State<Rows>, Path(id): Path<i64>, Json(body): Json<Value>) {
            for row in rows.lock().unwrap().iter_mut() {
                if row["id"] == id {
                    row["permission"] = body["permission"].clone();
                }
            }
        }
        let router = Router::new()
            .route("/api/connections/token", delete(|| async {}))
            .route("/api/networks/7/access", get(list).post(add))
            .route("/api/networks/7/access/{id}", delete(remove).put(change))
            .with_state(rows);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        url
    }

    #[tokio::test]
    async fn the_access_list_follows_the_network() {
        let by_hand = json!({
            "id": 5, "accessible_type": "character", "accessible_id": 9,
            "permission": "manager", "is_owner": true,
        });
        let rows: Rows = Arc::new(Mutex::new(vec![by_hand]));
        let telescope = Telescope::new(Client::new(), serve(Arc::clone(&rows)).await);
        let connection = Connection {
            token: "1|secret".to_owned(),
            network_id: 7,
            network_name: "Home".to_owned(),
        };
        let path = std::env::temp_dir().join(format!("standing-bot-ts-{}.db", std::process::id()));
        let store = Store::open(&path).await.unwrap();
        let characters = || -> Vec<i64> {
            let rows = rows.lock().unwrap();
            rows.iter()
                .map(|row| row["accessible_id"].as_i64().unwrap())
                .collect()
        };

        telescope
            .sync(&store, &connection, &desired(&[9, 1]))
            .await
            .unwrap();
        assert_eq!(characters(), [9, 1]);
        assert_eq!(
            store.telescope_grants(7).await.unwrap(),
            HashMap::from([(1, granted(Some(10), "member"))])
        );

        telescope
            .sync(&store, &connection, &desired(&[2]))
            .await
            .unwrap();
        assert_eq!(characters(), [9, 2]);

        let manager = Permission::Manager;
        store.set_telescope_permission(manager).await.unwrap();
        telescope
            .sync(&store, &connection, &desired(&[2]))
            .await
            .unwrap();
        assert_eq!(rows.lock().unwrap()[1]["permission"], "manager");

        store.set_telescope_connection(&connection).await.unwrap();
        assert_eq!(
            store.telescope_connection().await.unwrap(),
            Some(connection.clone())
        );
        telescope.disconnect(&store, &connection).await.unwrap();
        assert_eq!(store.telescope_connection().await.unwrap(), None);
        let left = store.telescope_grants(7).await.unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(characters(), [9]);
        assert!(left.is_empty());
    }

    #[test]
    fn a_refused_token_means_the_connection_is_lost() {
        let refused = |status| {
            let error = anyhow::Error::from(Refused {
                status,
                body: String::new(),
            });
            is_connection_lost(&error.context("reading the access list"))
        };
        assert!(refused(StatusCode::UNAUTHORIZED));
        assert!(refused(StatusCode::FORBIDDEN));
        assert!(!refused(StatusCode::BAD_GATEWAY));
    }
}
