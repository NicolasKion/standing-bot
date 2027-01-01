//! Pings one admin when the tracked access list needs a change.
//!
//! Discord shows "only you can see this" messages only as an answer to a
//! command, so the pings go to a private thread in the network channel.

use std::collections::{BTreeSet, HashSet};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serenity::all::{
    AutoArchiveDuration, ChannelId, ChannelType, CreateAllowedMentions, CreateMessage,
    CreateThread, Http, UserId,
};

use crate::access::{Extra, Outcome, Outstanding, Report};
use crate::app::App;
use crate::status::{is_not_found, truncate};

const THREAD_NAME: &str = "Access list changes";

/// The open changes the admin was already told about, as character ids.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Announced {
    add: BTreeSet<i64>,
    remove: BTreeSet<i64>,
}

/// Opens a private thread with the admin and says what it is for.
pub async fn open_thread(http: &Http, home: ChannelId, user: UserId) -> Result<ChannelId> {
    let thread = home
        .create_thread(
            http,
            CreateThread::new(THREAD_NAME)
                .kind(ChannelType::PrivateThread)
                .invitable(false)
                .auto_archive_duration(AutoArchiveDuration::OneWeek),
        )
        .await
        .context("creating the private thread")?
        .id;
    thread
        .add_thread_member(http, user)
        .await
        .context("adding the admin to the thread")?;
    let hello = format!(
        "<@{user}> I ping you here when a character has to be added to the access list or removed from it."
    );
    thread
        .send_message(http, ping(user, hello))
        .await
        .context("posting in the private thread")?;
    Ok(thread)
}

/// Pings the admin about changes that are new since the last ping. `members`
/// are the users who can see the network channel.
pub async fn announce(app: &App, http: &Http, members: &HashSet<UserId>) -> Result<()> {
    let Some(user) = app.store.acl_alert_user().await? else {
        return Ok(());
    };
    // Someone who cannot see the channel cannot be in a thread of it either.
    if !members.contains(&user) {
        return Ok(());
    }
    let Some(home) = app.home() else {
        return Ok(());
    };
    // An unreadable list says nothing about what has to change.
    let Some(Report {
        list_name,
        outcome: Outcome::Checked { missing, extra },
        ..
    }) = app.access_report()
    else {
        return Ok(());
    };

    let before = app.store.acl_announced().await?;
    let now = Announced {
        add: missing.iter().map(|entry| entry.character_id).collect(),
        remove: extra.iter().map(|entry| entry.character_id).collect(),
    };
    if now == before {
        return Ok(());
    }
    if let Some(text) = render(&list_name, &missing, &extra, &before) {
        let text = truncate(format!("<@{user}> {text}"));
        let sent = match app.store.acl_alert_thread().await? {
            Some(thread) => match thread.send_message(http, ping(user, text.clone())).await {
                Ok(_) => true,
                Err(error) if is_not_found(&error) => false,
                Err(error) => return Err(error).context("posting in the private thread"),
            },
            None => false,
        };
        // The thread was deleted, or the network moved to another channel.
        if !sent {
            let thread = open_thread(http, home.channel_id, user).await?;
            app.store.set_acl_alert_thread(Some(thread)).await?;
            thread
                .send_message(http, ping(user, text))
                .await
                .context("posting in the private thread")?;
        }
    }
    // Only after the ping went out, so a failed one is tried again.
    app.store.set_acl_announced(&now).await
}

/// A message that pings only `user`, whoever else the text mentions.
fn ping(user: UserId, text: String) -> CreateMessage {
    CreateMessage::new()
        .content(text)
        .allowed_mentions(CreateAllowedMentions::new().users([user]))
}

/// The changes not announced before, or `None` if there are only resolved
/// ones. Owners are left out, since a mention would pull them into the thread.
fn render(
    list: &str,
    missing: &[Outstanding],
    extra: &[Extra],
    before: &Announced,
) -> Option<String> {
    let add: Vec<&str> = missing
        .iter()
        .filter(|entry| !before.add.contains(&entry.character_id))
        .map(|entry| entry.name.as_str())
        .collect();
    let remove: Vec<&str> = extra
        .iter()
        .filter(|entry| !before.remove.contains(&entry.character_id))
        .map(|entry| entry.name.as_str())
        .collect();
    if add.is_empty() && remove.is_empty() {
        return None;
    }

    let mut text = format!("the access list **{list}** needs a change.");
    for (title, names) in [("Add", add), ("Remove", remove)] {
        if !names.is_empty() {
            text.push_str(&format!(
                "\n{title} ({}):\n```\n{}\n```",
                names.len(),
                names.join("\n")
            ));
        }
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::Verdict;

    fn missing(character_id: i64, name: &str) -> Outstanding {
        Outstanding {
            character_id,
            name: name.to_owned(),
            owner: UserId::new(7),
            verdict: Verdict::NotListed,
        }
    }

    fn extra(character_id: i64, name: &str) -> Extra {
        Extra {
            character_id,
            name: name.to_owned(),
        }
    }

    #[test]
    fn only_new_changes_are_announced() {
        let before = Announced {
            add: BTreeSet::from([1]),
            remove: BTreeSet::from([3]),
        };
        let text = render(
            "Home",
            &[missing(1, "Alpha"), missing(2, "Beta")],
            &[extra(3, "Gamma"), extra(4, "Delta")],
            &before,
        )
        .expect("there are new changes");
        assert_eq!(
            text,
            "the access list **Home** needs a change.\nAdd (1):\n```\nBeta\n```\nRemove (1):\n```\nDelta\n```"
        );
    }

    #[test]
    fn resolved_changes_are_not_announced() {
        let before = Announced {
            add: BTreeSet::from([1, 2]),
            remove: BTreeSet::from([3]),
        };
        assert_eq!(render("Home", &[missing(1, "Alpha")], &[], &before), None);
    }

    #[test]
    fn a_member_who_leaves_moves_from_add_to_remove() {
        let before = Announced {
            add: BTreeSet::from([1]),
            remove: BTreeSet::new(),
        };
        let text = render("Home", &[], &[extra(1, "Alpha")], &before);
        assert!(text.is_some_and(|text| text.contains("Remove (1):\n```\nAlpha")));
    }
}
