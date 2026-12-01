//! Posts the kills and losses of the network's characters in a channel.
//!
//! The killmails come from R2Z2, zKillboard's feed of numbered files. The
//! listener reads one file after the other and remembers the last number, so
//! a restart goes on where it stopped. R2Z2 keeps a file for about a day.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::StatusCode;
use reqwest::header::RETRY_AFTER;
use serde::Deserialize;
use serenity::all::{ChannelId, CreateEmbed, CreateMessage, Http, Timestamp};
use tracing::{debug, info, warn};

use crate::app::App;

/// Pause after a killmail. R2Z2 allows 15 requests a second per address, and
/// other services on the same address read it too.
const ITEM_PAUSE: Duration = Duration::from_millis(250);

/// Pause when the next file is not there yet, or a request failed.
const RETRY_PAUSE: Duration = Duration::from_secs(6);

/// Pause while no feed channel is set or the network is not known yet.
const IDLE_PAUSE: Duration = Duration::from_secs(15);

/// After this many missing files in a row the listener asks where the feed
/// is, in case its own number is older than what R2Z2 still keeps.
const MAX_MISSES: u32 = 10;

/// First wait after a 429. It doubles with each further one in a row.
const THROTTLE_PAUSE: Duration = Duration::from_secs(30);

/// R2Z2 blocks an address for an hour, so waiting longer makes no sense.
const THROTTLE_AT_MOST: Duration = Duration::from_secs(60 * 60);

/// zKillboard also sends killmails it only learned about later. Older ones
/// than this are not news anymore.
const MAX_AGE_SECS: i64 = 24 * 60 * 60;

/// How many killmail ids are remembered to not post one twice.
const SEEN: usize = 500;

/// How many of the network's pilots on a kill are named.
const NAMED_PILOTS: usize = 5;

const GREEN: u32 = 0x0057_F287;
const RED: u32 = 0x00ED_4245;

/// One file of the feed.
#[derive(Debug, Deserialize)]
pub struct Item {
    pub killmail_id: i64,
    pub esi: Killmail,
    #[serde(default)]
    pub zkb: Zkb,
}

#[derive(Debug, Deserialize)]
pub struct Killmail {
    pub killmail_time: String,
    pub solar_system_id: i64,
    pub victim: Victim,
    #[serde(default)]
    pub attackers: Vec<Attacker>,
}

#[derive(Debug, Deserialize)]
pub struct Victim {
    pub character_id: Option<i64>,
    pub corporation_id: Option<i64>,
    pub alliance_id: Option<i64>,
    pub ship_type_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct Attacker {
    pub character_id: Option<i64>,
    pub corporation_id: Option<i64>,
    pub faction_id: Option<i64>,
    pub ship_type_id: Option<i64>,
    #[serde(default)]
    pub damage_done: i64,
    #[serde(default)]
    pub final_blow: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct Zkb {
    #[serde(default, rename = "totalValue")]
    pub total_value: f64,
}

/// What a killmail is to the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Kill,
    Loss,
}

impl Killmail {
    /// A loss if the victim is in the network, a kill if only attackers are.
    /// `None` if the killmail has nothing to do with the network.
    pub fn outcome(&self, network: &HashSet<i64>) -> Option<Outcome> {
        if self
            .victim
            .character_id
            .is_some_and(|id| network.contains(&id))
        {
            return Some(Outcome::Loss);
        }
        self.pilots(network).next().map(|_| Outcome::Kill)
    }

    /// The network's characters among the attackers.
    fn pilots<'a>(&'a self, network: &'a HashSet<i64>) -> impl Iterator<Item = &'a Attacker> {
        self.attackers.iter().filter(|attacker| {
            attacker
                .character_id
                .is_some_and(|id| network.contains(&id))
        })
    }

    fn final_blow(&self) -> Option<&Attacker> {
        self.attackers.iter().find(|attacker| attacker.final_blow)
    }

    /// Every id the post shows by name.
    fn named_ids(&self, network: &HashSet<i64>) -> Vec<i64> {
        let victim = &self.victim;
        let mut ids: BTreeSet<i64> = [
            victim.character_id,
            victim.corporation_id,
            victim.alliance_id,
            victim.ship_type_id,
            Some(self.solar_system_id),
        ]
        .into_iter()
        .flatten()
        .collect();
        if let Some(attacker) = self.final_blow() {
            ids.extend(attacker.who());
            ids.extend(attacker.ship_type_id);
        }
        ids.extend(self.pilots(network).filter_map(|pilot| pilot.character_id));
        ids.into_iter().collect()
    }
}

impl Attacker {
    /// The character, or for an NPC its corporation or faction.
    fn who(&self) -> Option<i64> {
        self.character_id
            .or(self.corporation_id)
            .or(self.faction_id)
    }
}

/// The text of a post, apart from Discord's embed type so it can be tested.
#[derive(Debug, PartialEq, Eq)]
pub struct Post {
    pub outcome: Outcome,
    pub title: String,
    pub fields: Vec<(&'static str, String)>,
}

impl Post {
    pub fn new(
        item: &Item,
        outcome: Outcome,
        network: &HashSet<i64>,
        names: &HashMap<i64, String>,
    ) -> Self {
        let name = |id: Option<i64>| {
            id.and_then(|id| names.get(&id))
                .map_or("Unknown", String::as_str)
        };
        let killmail = &item.esi;
        let victim = &killmail.victim;

        let word = match outcome {
            Outcome::Kill => "Kill",
            Outcome::Loss => "Loss",
        };
        let title = format!(
            "{word}: {} in {}",
            name(victim.ship_type_id),
            name(Some(killmail.solar_system_id))
        );

        let group = name(victim.alliance_id.or(victim.corporation_id));
        let victim_text = match victim.character_id {
            Some(id) => format!("{}\n{group}", name(Some(id))),
            None => group.to_owned(),
        };
        let mut fields = vec![("Victim", victim_text)];

        if let Some(attacker) = killmail.final_blow() {
            let text = match attacker.ship_type_id {
                Some(ship) => format!("{}\n{}", name(attacker.who()), name(Some(ship))),
                None => name(attacker.who()).to_owned(),
            };
            fields.push(("Final blow", text));
        }
        fields.push(("Value", format!("{} ISK", isk(item.zkb.total_value))));

        let mut pilots: Vec<&Attacker> = killmail.pilots(network).collect();
        if !pilots.is_empty() {
            pilots.sort_by_key(|pilot| std::cmp::Reverse(pilot.damage_done));
            let mut listed: Vec<&str> = pilots
                .iter()
                .take(NAMED_PILOTS)
                .map(|pilot| name(pilot.character_id))
                .collect();
            let more = pilots.len().saturating_sub(NAMED_PILOTS);
            let more = format!("+{more} more");
            if pilots.len() > NAMED_PILOTS {
                listed.push(&more);
            }
            fields.push((
                "Ours",
                format!(
                    "{} ({} of {} involved)",
                    listed.join(", "),
                    pilots.len(),
                    killmail.attackers.len()
                ),
            ));
        }

        Self {
            outcome,
            title,
            fields,
        }
    }

    fn embed(&self, item: &Item) -> CreateEmbed {
        let mut embed = CreateEmbed::new()
            .title(&self.title)
            .url(format!("https://zkillboard.com/kill/{}/", item.killmail_id))
            .color(match self.outcome {
                Outcome::Kill => GREEN,
                Outcome::Loss => RED,
            })
            .fields(
                self.fields
                    .iter()
                    .map(|(label, text)| (*label, text.as_str(), true)),
            );
        if let Some(ship) = item.esi.victim.ship_type_id {
            embed = embed.thumbnail(format!(
                "https://images.evetech.net/types/{ship}/icon?size=64"
            ));
        }
        if let Ok(time) = Timestamp::parse(&item.esi.killmail_time) {
            embed = embed.timestamp(time);
        }
        embed
    }
}

/// An ISK value the short way: 1.25b, 340.5m, 12k.
fn isk(value: f64) -> String {
    if value >= 1e12 {
        format!("{:.2}t", value / 1e12)
    } else if value >= 1e9 {
        format!("{:.2}b", value / 1e9)
    } else if value >= 1e6 {
        format!("{:.1}m", value / 1e6)
    } else {
        format!("{:.0}k", value / 1e3)
    }
}

/// The wait after the `nth` 429 in a row, counted from 1.
fn throttled_wait(nth: u32, retry_after: Option<Duration>) -> Duration {
    THROTTLE_PAUSE
        .saturating_mul(2_u32.saturating_pow(nth.saturating_sub(1)))
        .max(retry_after.unwrap_or_default())
        .min(THROTTLE_AT_MOST)
}

enum Fetched {
    Item(Box<Item>),
    /// The file is there but is not a killmail the bot can read.
    Unreadable(String),
    Missing,
    Throttled(Option<Duration>),
}

pub struct Feed {
    app: Arc<App>,
    discord: Arc<Http>,
    http: reqwest::Client,
    /// Killmails handled lately, oldest first.
    seen: VecDeque<i64>,
}

impl Feed {
    pub fn new(app: Arc<App>, discord: Arc<Http>, http: reqwest::Client) -> Self {
        Self {
            app,
            discord,
            http,
            seen: VecDeque::with_capacity(SEEN),
        }
    }

    /// Runs forever. While no feed channel is set it does not touch R2Z2.
    pub async fn run(mut self) {
        let mut sequence = None;
        let mut misses = 0;
        let mut throttles = 0;
        loop {
            let (Some(channel), Some(network)) = (self.app.feed_channel(), self.app.network())
            else {
                // The next start reads the stored number again, or begins now.
                sequence = None;
                tokio::time::sleep(IDLE_PAUSE).await;
                continue;
            };
            let current = match sequence {
                Some(current) => current,
                None => match self.start().await {
                    Ok(start) => {
                        info!("kill feed: listening from {start}");
                        sequence = Some(start);
                        start
                    }
                    Err(error) => {
                        warn!("kill feed: no place to start from: {error:#}");
                        tokio::time::sleep(RETRY_PAUSE).await;
                        continue;
                    }
                },
            };

            let fetched = self.fetch(current).await;
            if !matches!(fetched, Ok(Fetched::Throttled(_))) {
                throttles = 0;
            }
            let pause = match fetched {
                Ok(Fetched::Item(item)) => {
                    self.handle(channel, &network, &item).await;
                    ITEM_PAUSE
                }
                Ok(Fetched::Unreadable(error)) => {
                    warn!("kill feed: skipping {current}: {error}");
                    ITEM_PAUSE
                }
                Ok(Fetched::Missing) => {
                    misses += 1;
                    if misses >= MAX_MISSES {
                        misses = 0;
                        match self.head().await {
                            // Behind what R2Z2 still keeps.
                            Ok(head) if head >= current => {
                                info!("kill feed: skipped ahead from {current} to {head}");
                                sequence = Some(head);
                                continue;
                            }
                            Ok(_) => {}
                            Err(error) => warn!("kill feed: {error:#}"),
                        }
                    }
                    tokio::time::sleep(RETRY_PAUSE).await;
                    continue;
                }
                Ok(Fetched::Throttled(retry_after)) => {
                    throttles += 1;
                    let wait = throttled_wait(throttles, retry_after);
                    warn!("kill feed: rate limited, waiting {}s", wait.as_secs());
                    tokio::time::sleep(wait).await;
                    continue;
                }
                Err(error) => {
                    warn!("kill feed: could not read {current}: {error:#}");
                    tokio::time::sleep(RETRY_PAUSE).await;
                    continue;
                }
            };

            misses = 0;
            if let Err(error) = self.app.store.set_feed_sequence(current).await {
                warn!("kill feed: could not store the sequence: {error:#}");
            }
            sequence = Some(current + 1);
            tokio::time::sleep(pause).await;
        }
    }

    /// After the stored number, or where the feed is now.
    async fn start(&self) -> Result<i64> {
        match self.app.store.feed_sequence().await? {
            Some(stored) => Ok(stored + 1),
            None => self.head().await,
        }
    }

    /// The newest file of the feed.
    async fn head(&self) -> Result<i64> {
        #[derive(Deserialize)]
        struct Head {
            sequence: i64,
        }
        let url = format!("{}/sequence.json", self.app.config.r2z2_url);
        let head: Head = self
            .http
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .context("asking R2Z2 for its sequence")?
            .json()
            .await
            .context("reading R2Z2's sequence")?;
        Ok(head.sequence)
    }

    async fn fetch(&self, sequence: i64) -> Result<Fetched> {
        let url = format!("{}/{sequence}.json", self.app.config.r2z2_url);
        let response = self.http.get(url).send().await?;
        match response.status() {
            StatusCode::NOT_FOUND => Ok(Fetched::Missing),
            StatusCode::TOO_MANY_REQUESTS => {
                let retry_after = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse().ok())
                    .map(Duration::from_secs);
                Ok(Fetched::Throttled(retry_after))
            }
            status if !status.is_success() => anyhow::bail!("R2Z2 answered {status}"),
            _ => {
                let body = response.bytes().await?;
                Ok(match serde_json::from_slice(&body) {
                    Ok(item) => Fetched::Item(Box::new(item)),
                    Err(error) => Fetched::Unreadable(error.to_string()),
                })
            }
        }
    }

    /// Posts the killmail if it is news about the network.
    async fn handle(&mut self, channel: ChannelId, network: &HashSet<i64>, item: &Item) {
        let Some(outcome) = item.esi.outcome(network) else {
            return;
        };
        if self.seen.contains(&item.killmail_id) {
            return;
        }
        if self.seen.len() == SEEN {
            self.seen.pop_front();
        }
        self.seen.push_back(item.killmail_id);

        let age = Timestamp::parse(&item.esi.killmail_time)
            .map(|time| Timestamp::now().unix_timestamp() - time.unix_timestamp());
        if age.is_ok_and(|age| age > MAX_AGE_SECS) {
            debug!("kill feed: killmail {} is old news", item.killmail_id);
            return;
        }

        let ids = item.esi.named_ids(network);
        let names = self.app.esi.names(&ids).await.unwrap_or_else(|error| {
            warn!(
                "kill feed: no names for killmail {}: {error}",
                item.killmail_id
            );
            HashMap::new()
        });
        let post = Post::new(item, outcome, network, &names);
        let message = CreateMessage::new().embed(post.embed(item));
        match channel.send_message(&self.discord, message).await {
            Ok(_) => info!("kill feed: posted killmail {}", item.killmail_id),
            Err(error) => warn!(
                "kill feed: could not post killmail {}: {error}",
                item.killmail_id
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file as R2Z2 serves it, cut down to two attackers and no items.
    const ITEM: &str = r#"{"killmail_id": 140277609, "hash": "6182e784", "esi": {"attackers": [{"alliance_id": 99015045, "character_id": 819397050, "corporation_id": 1150722203, "damage_done": 461, "final_blow": true, "security_status": 4.2, "ship_type_id": 24690, "weapon_type_id": 2446}, {"alliance_id": 99015045, "corporation_id": 1150722203, "damage_done": 0, "final_blow": false, "security_status": 0, "ship_type_id": 12200}], "killmail_id": 140277609, "killmail_time": "2026-12-01T07:54:45Z", "solar_system_id": 30004504, "victim": {"alliance_id": 99014695, "character_id": 2112045309, "corporation_id": 98280176, "damage_taken": 461, "items": [], "position": {"x": -228362516714.1417, "y": 2488688742.640621, "z": 215668318867.1175}, "ship_type_id": 670}}, "zkb": {"locationID": 60010825, "hash": "6182e784", "fittedValue": 10000, "droppedValue": 0, "destroyedValue": 10000, "totalValue": 1250000000, "points": 1, "npc": false, "solo": false, "awox": false, "labels": ["pvp"], "attackerCount": 2}, "uploaded_at": 1796111810, "sequence_id": 100805260}"#;

    const VICTIM: i64 = 2_112_045_309;
    const KILLER: i64 = 819_397_050;

    fn item() -> Item {
        serde_json::from_str(ITEM).expect("the sample item parses")
    }

    fn network(ids: &[i64]) -> HashSet<i64> {
        ids.iter().copied().collect()
    }

    fn names() -> HashMap<i64, String> {
        [
            (VICTIM, "Victim Pilot"),
            (99_014_695, "Victim Alliance"),
            (98_280_176, "Victim Corp"),
            (670, "Capsule"),
            (30_004_504, "Jita"),
            (KILLER, "Killer Pilot"),
            (24_690, "Hyperion"),
        ]
        .into_iter()
        .map(|(id, name)| (id, name.to_owned()))
        .collect()
    }

    #[test]
    fn victim_in_the_network_is_a_loss() {
        let killmail = item().esi;
        assert_eq!(killmail.outcome(&network(&[VICTIM])), Some(Outcome::Loss));
        // Shot by one of our own: still a loss.
        assert_eq!(
            killmail.outcome(&network(&[VICTIM, KILLER])),
            Some(Outcome::Loss)
        );
    }

    #[test]
    fn attacker_in_the_network_is_a_kill() {
        let killmail = item().esi;
        assert_eq!(killmail.outcome(&network(&[KILLER])), Some(Outcome::Kill));
        assert_eq!(killmail.outcome(&network(&[1])), None);
    }

    #[test]
    fn names_are_asked_once_each() {
        let ids = item().esi.named_ids(&network(&[KILLER]));
        assert_eq!(
            ids,
            [
                670, 24_690, 30_004_504, 98_280_176, 99_014_695, KILLER, VICTIM
            ]
        );
    }

    #[test]
    fn kill_names_our_pilots() {
        let item = item();
        let network = network(&[KILLER]);
        let post = Post::new(&item, Outcome::Kill, &network, &names());
        assert_eq!(post.title, "Kill: Capsule in Jita");
        assert_eq!(
            post.fields,
            [
                ("Victim", "Victim Pilot\nVictim Alliance".to_owned()),
                ("Final blow", "Killer Pilot\nHyperion".to_owned()),
                ("Value", "1.25b ISK".to_owned()),
                ("Ours", "Killer Pilot (1 of 2 involved)".to_owned()),
            ]
        );
    }

    #[test]
    fn loss_has_no_pilots_of_ours() {
        let item = item();
        let network = network(&[VICTIM]);
        let post = Post::new(&item, Outcome::Loss, &network, &names());
        assert_eq!(post.title, "Loss: Capsule in Jita");
        assert_eq!(post.fields.len(), 3);
    }

    #[test]
    fn missing_names_do_not_break_the_post() {
        let item = item();
        let post = Post::new(&item, Outcome::Loss, &network(&[VICTIM]), &HashMap::new());
        assert_eq!(post.title, "Loss: Unknown in Unknown");
    }

    #[test]
    fn many_pilots_are_cut_short() {
        let mut item = item();
        let ours: Vec<i64> = (1..=7).collect();
        item.esi.attackers = ours
            .iter()
            .map(|&id| Attacker {
                character_id: Some(id),
                corporation_id: None,
                faction_id: None,
                ship_type_id: None,
                damage_done: id,
                final_blow: false,
            })
            .collect();
        let names: HashMap<i64, String> = ours.iter().map(|&id| (id, format!("P{id}"))).collect();
        let post = Post::new(&item, Outcome::Kill, &network(&ours), &names);
        assert_eq!(
            post.fields.last(),
            Some(&(
                "Ours",
                "P7, P6, P5, P4, P3, +2 more (7 of 7 involved)".to_owned()
            ))
        );
    }

    #[test]
    fn isk_is_short() {
        assert_eq!(isk(2.5e12), "2.50t");
        assert_eq!(isk(1.25e9), "1.25b");
        assert_eq!(isk(340.46e6), "340.5m");
        assert_eq!(isk(12_400.0), "12k");
    }

    #[test]
    fn throttle_wait_doubles_up_to_an_hour() {
        let waits: Vec<u64> = (1..=4)
            .map(|nth| throttled_wait(nth, None).as_secs())
            .collect();
        assert_eq!(waits, [30, 60, 120, 240]);
        assert_eq!(throttled_wait(20, None), THROTTLE_AT_MOST);
        assert_eq!(
            throttled_wait(1, Some(Duration::from_secs(300))),
            Duration::from_secs(300)
        );
    }
}
