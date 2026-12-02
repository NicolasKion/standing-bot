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
use serenity::all::{ChannelId, CreateEmbed, CreateEmbedAuthor, CreateMessage, Http, Timestamp};
use tracing::{debug, info, warn};

use crate::app::App;
use crate::esi::EsiError;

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

/// How many systems are remembered with their region.
const REGIONS: usize = 2000;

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
    pub alliance_id: Option<i64>,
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
            ids.extend(attacker.group());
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

    /// The alliance, or the corporation of a character without one.
    fn group(&self) -> Option<i64> {
        self.alliance_id
            .or(self.corporation_id.filter(|_| self.character_id.is_some()))
    }
}

/// The class of a wormhole system, told by the number of its region.
fn wormhole_class(region_id: i64) -> Option<u8> {
    match region_id {
        11_000_001..=11_000_003 => Some(1),
        11_000_004..=11_000_008 => Some(2),
        11_000_009..=11_000_015 => Some(3),
        11_000_016..=11_000_023 => Some(4),
        11_000_024..=11_000_029 => Some(5),
        11_000_030 => Some(6),
        _ => None,
    }
}

/// A name in bold that leads to the character's zKillboard page.
fn character_link(id: i64, name: &str) -> String {
    format!("**[{name}](https://zkillboard.com/character/{id}/)**")
}

/// The text of a post, apart from Discord's embed type so it can be tested.
#[derive(Debug, PartialEq, Eq)]
pub struct Post {
    pub outcome: Outcome,
    /// The victim, shown above the title.
    pub author: String,
    pub title: String,
    pub description: String,
    pub fields: Vec<(&'static str, String)>,
}

impl Post {
    pub fn new(
        item: &Item,
        outcome: Outcome,
        network: &HashSet<i64>,
        region: Option<i64>,
        names: &HashMap<i64, String>,
    ) -> Self {
        let name = |id: Option<i64>| {
            id.and_then(|id| names.get(&id))
                .map_or("Unknown", String::as_str)
        };
        let killmail = &item.esi;
        let victim = &killmail.victim;

        let author = name(victim.character_id.or(victim.corporation_id)).to_owned();
        let ship = name(victim.ship_type_id);
        let title = format!("{author}'s {ship}");

        let system = name(Some(killmail.solar_system_id));
        let class = region
            .and_then(wormhole_class)
            .map(|class| format!(" (C{class})"))
            .unwrap_or_default();
        let value = format!("{} ISK", isk(item.zkb.total_value));

        let mut description = match victim.character_id {
            Some(id) => format!(
                "{} (*{}*)",
                character_link(id, &author),
                name(victim.alliance_id.or(victim.corporation_id))
            ),
            None => match victim.alliance_id {
                Some(alliance) => format!("**{author}** (*{}*)", name(Some(alliance))),
                None => format!("**{author}**"),
            },
        };
        description.push_str(&format!(" lost their **{ship}** in **{system}**{class}"));
        if region.is_some() {
            description.push_str(&format!(" (*{}*)", name(region)));
        }
        description.push('.');

        if let Some(attacker) = killmail.final_blow() {
            description.push_str(" Final Blow by ");
            description.push_str(&match attacker.character_id {
                Some(id) => character_link(id, name(Some(id))),
                None => format!("**{}**", name(attacker.who())),
            });
            if let Some(group) = attacker.group() {
                description.push_str(&format!(" (*{}*)", name(Some(group))));
            }
            let others = killmail.attackers.len().saturating_sub(1);
            if others == 0 {
                description.push_str(", solo,");
            }
            if let Some(ship) = attacker.ship_type_id {
                description.push_str(&format!(" in their **{}**", name(Some(ship))));
            }
            match others {
                0 => {}
                1 => description.push_str(" along with 1 other pilot"),
                _ => description.push_str(&format!(" along with {others} other pilots")),
            }
            description.push('.');
        }
        description.push_str(&format!(" Total Value: {value}"));

        let mut fields = vec![
            ("Killmail Value", value),
            ("System", format!("{system}{class}")),
        ];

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
            author,
            title,
            description,
            fields,
        }
    }

    fn embed(&self, item: &Item) -> CreateEmbed {
        let victim = &item.esi.victim;
        let mut author = CreateEmbedAuthor::new(&self.author);
        if let Some(id) = victim.character_id {
            author = author
                .icon_url(format!(
                    "https://images.evetech.net/characters/{id}/portrait?size=64"
                ))
                .url(format!("https://zkillboard.com/character/{id}/"));
        } else if let Some(id) = victim.corporation_id {
            author = author.icon_url(format!(
                "https://images.evetech.net/corporations/{id}/logo?size=64"
            ));
        }
        let mut embed = CreateEmbed::new()
            .author(author)
            .title(&self.title)
            .url(format!("https://zkillboard.com/kill/{}/", item.killmail_id))
            .description(&self.description)
            .color(match self.outcome {
                Outcome::Kill => GREEN,
                Outcome::Loss => RED,
            })
            .fields(
                self.fields
                    .iter()
                    .map(|(label, text)| (*label, text.as_str(), *label != "Ours")),
            );
        if let Some(ship) = victim.ship_type_id {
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

/// An ISK value in full, with the cents only when there are any:
/// 79,990,709.97, 2,158,754,336.4, 10,000.
fn isk(value: f64) -> String {
    let text = format!("{:.2}", value.max(0.0));
    let (whole, cents) = text.split_once('.').unwrap_or((&text, ""));
    let mut grouped = String::with_capacity(text.len() + whole.len() / 3);
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    let cents = cents.trim_end_matches('0');
    if !cents.is_empty() {
        grouped.push('.');
        grouped.push_str(cents);
    }
    grouped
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
    /// The region of each system asked for so far.
    regions: HashMap<i64, i64>,
}

impl Feed {
    pub fn new(app: Arc<App>, discord: Arc<Http>, http: reqwest::Client) -> Self {
        Self {
            app,
            discord,
            http,
            seen: VecDeque::with_capacity(SEEN),
            regions: HashMap::new(),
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

    /// The region of a system, or `None` if ESI does not say. The post then
    /// goes out without it.
    async fn region(&mut self, system_id: i64) -> Option<i64> {
        if let Some(region) = self.regions.get(&system_id) {
            return Some(*region);
        }
        match self.app.esi.region_of(system_id).await {
            Ok(region) => {
                if self.regions.len() >= REGIONS {
                    self.regions.clear();
                }
                self.regions.insert(system_id, region);
                Some(region)
            }
            Err(error) => {
                warn!("kill feed: no region for system {system_id}: {error}");
                None
            }
        }
    }

    /// The names of `ids`, as far as the database or ESI knows them.
    async fn names(&self, ids: &[i64]) -> HashMap<i64, String> {
        let mut names = self.app.store.names(ids).await.unwrap_or_else(|error| {
            warn!("kill feed: could not read stored names: {error:#}");
            HashMap::new()
        });
        let unknown: Vec<i64> = ids
            .iter()
            .copied()
            .filter(|id| !names.contains_key(id))
            .collect();
        if unknown.is_empty() {
            return names;
        }
        let found = match self.app.esi.names(&unknown).await {
            Ok(found) => found,
            Err(EsiError::Throttled { .. }) => {
                warn!("kill feed: no names, ESI rate limit hit");
                return names;
            }
            // ESI refuses the whole list when it does not know one id.
            Err(_) => self.names_one_by_one(&unknown).await,
        };
        if let Err(error) = self.app.store.store_names(&found).await {
            warn!("kill feed: could not store names: {error:#}");
        }
        names.extend(found);
        names
    }

    /// Asks for each name on its own. The name lookup does not know some
    /// characters that exist, those are read from the character itself.
    async fn names_one_by_one(&self, ids: &[i64]) -> HashMap<i64, String> {
        let mut names = HashMap::new();
        for &id in ids {
            let name = match self.app.esi.names(&[id]).await {
                Ok(mut found) => found.remove(&id),
                Err(EsiError::Throttled { .. }) => break,
                Err(_) => match self.app.esi.character_name(id).await {
                    Ok(name) => Some(name),
                    Err(EsiError::Throttled { .. }) => break,
                    Err(error) => {
                        warn!("kill feed: no name for {id}: {error}");
                        None
                    }
                },
            };
            names.extend(name.map(|name| (id, name)));
        }
        names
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

        let region = self.region(item.esi.solar_system_id).await;
        let mut ids = item.esi.named_ids(network);
        ids.extend(region);
        let names = self.names(&ids).await;
        let post = Post::new(item, outcome, network, region, &names);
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
    const REGION: i64 = 10_000_002;
    const WORMHOLE_REGION: i64 = 11_000_007;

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
            (1_150_722_203, "Killer Corp"),
            (99_015_045, "Killer Alliance"),
            (REGION, "The Forge"),
            (WORMHOLE_REGION, "B-R00007"),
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
                670, 24_690, 30_004_504, 98_280_176, 99_014_695, 99_015_045, KILLER, VICTIM
            ]
        );
    }

    #[test]
    fn kill_reads_like_a_sentence() {
        let item = item();
        let network = network(&[KILLER]);
        let post = Post::new(&item, Outcome::Kill, &network, Some(REGION), &names());
        assert_eq!(post.author, "Victim Pilot");
        assert_eq!(post.title, "Victim Pilot's Capsule");
        assert_eq!(
            post.description,
            "**[Victim Pilot](https://zkillboard.com/character/2112045309/)** \
             (*Victim Alliance*) lost their **Capsule** in **Jita** (*The Forge*). \
             Final Blow by **[Killer Pilot](https://zkillboard.com/character/819397050/)** \
             (*Killer Alliance*) in their **Hyperion** along with 1 other pilot. \
             Total Value: 1,250,000,000 ISK"
        );
        assert_eq!(
            post.fields,
            [
                ("Killmail Value", "1,250,000,000 ISK".to_owned()),
                ("System", "Jita".to_owned()),
                ("Ours", "Killer Pilot (1 of 2 involved)".to_owned()),
            ]
        );
    }

    #[test]
    fn loss_has_no_pilots_of_ours() {
        let item = item();
        let network = network(&[VICTIM]);
        let post = Post::new(&item, Outcome::Loss, &network, Some(REGION), &names());
        assert_eq!(post.fields.len(), 2);
    }

    #[test]
    fn wormhole_systems_show_their_class() {
        let item = item();
        let network = network(&[VICTIM]);
        let post = Post::new(
            &item,
            Outcome::Loss,
            &network,
            Some(WORMHOLE_REGION),
            &names(),
        );
        assert!(
            post.description.contains("in **Jita** (C2) (*B-R00007*)."),
            "{}",
            post.description
        );
        assert_eq!(post.fields[1], ("System", "Jita (C2)".to_owned()));
    }

    #[test]
    fn solo_kill_says_so() {
        let mut item = item();
        item.esi.attackers.truncate(1);
        let post = Post::new(&item, Outcome::Loss, &network(&[VICTIM]), None, &names());
        assert!(
            post.description.contains(
                "lost their **Capsule** in **Jita**. Final Blow by \
                 **[Killer Pilot](https://zkillboard.com/character/819397050/)** \
                 (*Killer Alliance*), solo, in their **Hyperion**. Total"
            ),
            "{}",
            post.description
        );
    }

    #[test]
    fn missing_names_do_not_break_the_post() {
        let item = item();
        let post = Post::new(
            &item,
            Outcome::Loss,
            &network(&[VICTIM]),
            None,
            &HashMap::new(),
        );
        assert_eq!(post.title, "Unknown's Unknown");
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
                alliance_id: None,
                faction_id: None,
                ship_type_id: None,
                damage_done: id,
                final_blow: false,
            })
            .collect();
        let names: HashMap<i64, String> = ours.iter().map(|&id| (id, format!("P{id}"))).collect();
        let post = Post::new(&item, Outcome::Kill, &network(&ours), None, &names);
        assert_eq!(
            post.fields.last(),
            Some(&(
                "Ours",
                "P7, P6, P5, P4, P3, +2 more (7 of 7 involved)".to_owned()
            ))
        );
    }

    #[test]
    fn isk_is_written_in_full() {
        assert_eq!(isk(79_990_709.97), "79,990,709.97");
        assert_eq!(isk(2_158_754_336.4), "2,158,754,336.4");
        assert_eq!(isk(10_000.0), "10,000");
        assert_eq!(isk(999.0), "999");
        assert_eq!(isk(0.0), "0");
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
