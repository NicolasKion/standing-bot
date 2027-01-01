//! The Discord side: slash commands and who counts as a channel member.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use serenity::all::{
    Channel, ChannelId, Command, CommandDataOption, CommandDataOptionValue, CommandInteraction,
    CommandOptionType, ComponentInteraction, ComponentInteractionDataKind, Context,
    CreateActionRow, CreateAttachment, CreateAutocompleteResponse, CreateButton, CreateCommand,
    CreateCommandOption, CreateInteractionResponse, CreateInteractionResponseMessage,
    CreateMessage, CreateSelectMenu, CreateSelectMenuKind, CreateSelectMenuOption,
    EditInteractionResponse, EventHandler, GuildChannel, GuildId, GuildMemberUpdateEvent, Http,
    Interaction, Member, Permissions, Ready, Role, RoleId, User, UserId,
};
use serenity::async_trait;
use tracing::{error, info, warn};

use crate::access::Report;
use crate::alerts;
use crate::app::{App, LoginScopes};
use crate::status::{self, truncate};
use crate::store::{Character, Home, TrackedList};
use crate::telescope::Permission;
use crate::zkill;

/// Discord returns at most this many members per request.
const MEMBER_PAGE: u64 = 1000;

/// Discord takes this many characters per message.
const DISCORD_MESSAGE: usize = 2000;

/// Id of the menu that picks the character to remove.
const UNLINK_MENU: &str = "standings:unlink";

/// Discord shows at most this many autocomplete or menu choices.
const MAX_CHOICES: usize = 25;

/// Discord drops an autocomplete reply after three seconds.
const AUTOCOMPLETE_WAIT: Duration = Duration::from_millis(2500);

/// Everyone who can see the channel, bots excluded.
///
/// This asks Discord directly instead of trusting the gateway cache, because a
/// half-filled cache would make members look like they left.
pub async fn channel_members(
    http: &Http,
    guild_id: GuildId,
    channel_id: ChannelId,
) -> Result<HashSet<UserId>> {
    let guild = guild_id
        .to_partial_guild(http)
        .await
        .context("fetching the Discord server")?;
    let Channel::Guild(channel) = channel_id
        .to_channel(http)
        .await
        .context("fetching the Discord channel")?
    else {
        anyhow::bail!("channel {channel_id} is not a server channel");
    };

    let mut members = HashSet::new();
    let mut after = None;
    loop {
        let page = guild_id
            .members(http, Some(MEMBER_PAGE), after)
            .await
            .context("listing the server members")?;
        for member in &page {
            if !member.user.bot && guild.user_permissions_in(&channel, member).view_channel() {
                members.insert(member.user.id);
            }
        }
        match page.last() {
            Some(last) if page.len() as u64 == MEMBER_PAGE => after = Some(last.user.id),
            _ => return Ok(members),
        }
    }
}

pub struct Handler {
    app: Arc<App>,
}

impl Handler {
    pub fn new(app: Arc<App>) -> Self {
        Self { app }
    }

    async fn command(
        &self,
        http: &Arc<Http>,
        command: &CommandInteraction,
    ) -> Result<EditInteractionResponse> {
        let reply = EditInteractionResponse::new();
        let name = subcommand_name(command);
        if name == "setup" {
            return self.setup(http, command).await;
        }

        let Some(home) = self.app.home() else {
            return Ok(reply.content(
                "I am not set up yet. A server admin has to run `/standings-admin setup` in the channel I should use.",
            ));
        };
        // Admin commands work in any channel of the server.
        if matches!(
            name,
            "whois"
                | "kick"
                | "add"
                | "blue"
                | "unblue"
                | "zkill"
                | "killfeed"
                | "telescope"
                | "acl-pings"
        ) {
            if command.guild_id != Some(home.guild_id) || !may_manage(command) {
                return Ok(reply.content("Only members who can manage the server can run this."));
            }
            return match name {
                "whois" => self.whois(command).await,
                "add" => self.add_manual(command).await,
                "blue" => self.blue(command).await,
                "unblue" => self.unblue(command).await,
                "zkill" => self.zkill(http, home).await,
                "killfeed" => self.killfeed(http, command).await,
                "telescope" => self.telescope(http, home, command).await,
                "acl-pings" => self.acl_pings(http, home, command).await,
                _ => self.kick(command).await,
            };
        }
        // Commands work anywhere in the server, in case the network channel is
        // read-only. What counts is that the caller can see that channel.
        if !self.sees_home(http, home, command).await? {
            return Ok(reply.content("This is only for members of the standings channel."));
        }

        match name {
            "auth" => self.auth(command),
            "characters" => self.characters(command.user.id).await,
            "unlink" => self.unlink(command).await,
            "access" => {
                let report = self.app.access_report();
                Ok(reply.content(truncate(describe_access(report.as_ref()))))
            }
            "access-list" => self.access_list(command).await,
            other => Ok(reply.content(format!("Unknown command {other}."))),
        }
    }

    /// Suggests the user's own characters or access lists while they type.
    async fn autocomplete(&self, http: &Http, command: &CommandInteraction) {
        let Some(focused) = command.data.autocomplete() else {
            return;
        };
        let user = command.user.id;
        let names: Vec<String> = match subcommand_name(command) {
            "unlink" => match self.app.store.characters_of(user).await {
                Ok(characters) => characters.into_iter().map(|c| c.name).collect(),
                Err(error) => {
                    warn!("could not load characters for autocomplete: {error:#}");
                    Vec::new()
                }
            },
            "access-list" => self.list_names(user).await,
            "unblue" if may_manage(command) => match self.app.store.blue_contacts().await {
                Ok(blues) => blues.into_iter().map(|blue| blue.name).collect(),
                Err(error) => {
                    warn!("could not load blue contacts for autocomplete: {error:#}");
                    Vec::new()
                }
            },
            "whois" | "kick" if may_manage(command) => match self.app.store.characters().await {
                Ok(characters) => characters.into_iter().map(|c| c.name).collect(),
                Err(error) => {
                    warn!("could not load characters for autocomplete: {error:#}");
                    Vec::new()
                }
            },
            _ => Vec::new(),
        };

        let typed = focused.value.trim().to_lowercase();
        let mut response = CreateAutocompleteResponse::new();
        let matches = names
            .iter()
            .filter(|name| name.to_lowercase().contains(&typed))
            .take(MAX_CHOICES);
        for name in matches {
            response = response.add_string_choice(name, name);
        }
        let response = CreateInteractionResponse::Autocomplete(response);
        if let Err(error) = command.create_response(http, response).await {
            warn!("could not answer autocomplete: {error}");
        }
    }

    /// Access list names for autocomplete. Without a cached answer this asks
    /// ESI and waits only as long as Discord gives an autocomplete reply; the
    /// lookup keeps running, so the next keystroke finds the names.
    async fn list_names(&self, user: UserId) -> Vec<String> {
        let cached = self.app.list_names(user);
        if !cached.is_empty() {
            return cached;
        }
        let app = Arc::clone(&self.app);
        let lookup = tokio::spawn(async move { app.managed_lists(user).await });
        match tokio::time::timeout(AUTOCOMPLETE_WAIT, lookup).await {
            Ok(Ok(Ok(lists))) => lists.into_values().collect(),
            Ok(Ok(Err(error))) => {
                warn!("could not load access lists for autocomplete: {error:#}");
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Makes the channel the command ran in the home of the network.
    async fn setup(
        &self,
        http: &Http,
        command: &CommandInteraction,
    ) -> Result<EditInteractionResponse> {
        let reply = EditInteractionResponse::new();
        let Some(guild_id) = command.guild_id else {
            return Ok(reply.content("Run this in a channel of your server."));
        };
        if !may_manage(command) {
            return Ok(reply.content("Only members who can manage the server can run this."));
        }
        // One instance serves one server, and another server must not take it over.
        if self
            .app
            .home()
            .is_some_and(|home| home.guild_id != guild_id)
        {
            return Ok(reply.content("This bot is already set up in another server."));
        }

        let channel_id = command.channel_id;
        let moved = self
            .app
            .home()
            .is_none_or(|home| home.channel_id != channel_id);
        let home = Home {
            guild_id,
            channel_id,
        };
        self.app.store.set_home(home).await?;
        if moved {
            self.app.store.clear_status_message().await?;
            self.app.store.set_acl_alert_thread(None).await?;
        }
        self.app.set_home(home);
        info!("set up in server {guild_id}, channel {channel_id}");

        if let Err(error) =
            status::publish(&self.app, http, "**Standings network**\nSetting up...").await
        {
            warn!("setup could not post in {channel_id}: {error:#}");
            return Ok(reply.content(
                "I cannot post in this channel. Give me View Channel and Send Messages here, then run `/standings-admin setup` again.",
            ));
        }
        self.app.sync.notify_one();

        Ok(reply.content(
            "Done. The members of this channel form the network now, and the pinned message shows its state and has the buttons to add characters.",
        ))
    }

    /// The user an admin command is about: given directly, or as the owner of
    /// a character.
    async fn target(&self, command: &CommandInteraction) -> Result<Result<UserId, String>> {
        if let Some(user) = option(command, "user").and_then(|value| value.as_user_id()) {
            return Ok(Ok(user));
        }
        let Some(name) = option(command, "character").and_then(|value| value.as_str()) else {
            return Ok(Err("Give me a user or a character name.".to_owned()));
        };
        Ok(self
            .app
            .store
            .owner_of(name)
            .await?
            .ok_or_else(|| format!("No linked character is named {name}.")))
    }

    /// Lists every character of a user, found directly or through one of
    /// their characters.
    async fn whois(&self, command: &CommandInteraction) -> Result<EditInteractionResponse> {
        let reply = EditInteractionResponse::new();
        let user = match self.target(command).await? {
            Ok(user) => user,
            Err(problem) => return Ok(reply.content(problem)),
        };
        let characters = self.app.store.characters_of(user).await?;
        if characters.is_empty() {
            return Ok(reply.content(format!("<@{user}> has no characters linked.")));
        }
        let names: Vec<String> = characters
            .iter()
            .map(|c| format!("- {}{}", c.name, note(c)))
            .collect();
        Ok(reply.content(truncate(format!(
            "<@{user}> has {} characters linked:\n{}",
            characters.len(),
            names.join("\n")
        ))))
    }

    /// Adds a character for a member who cannot log in with it. The others set
    /// it blue; its own contacts stay untouched.
    async fn add_manual(&self, command: &CommandInteraction) -> Result<EditInteractionResponse> {
        let reply = EditInteractionResponse::new();
        let user = option(command, "user").and_then(|value| value.as_user_id());
        let name = option(command, "character").and_then(CommandDataOptionValue::as_str);
        let (Some(user), Some(name)) = (user, name) else {
            return Ok(reply.content("Give me the user and the character name."));
        };

        let Some((character_id, name)) = self.app.esi.character_by_name(name.trim()).await? else {
            return Ok(reply.content(format!(
                "EVE knows no character named {name}. The name has to match exactly."
            )));
        };
        if !self
            .app
            .store
            .add_manual_character(character_id, &name, user)
            .await?
        {
            return Ok(reply.content(format!("{name} is already linked.")));
        }
        self.app.sync.notify_one();
        info!("{} added {name} by hand for {user}", command.user.id);
        Ok(reply.content(format!(
            "Added {name} for <@{user}>. Everyone in the network sets it blue. I cannot set contacts on {name} itself, so its owner has to set the others blue by hand. A normal login later replaces this."
        )))
    }

    /// Lists the extra blue contacts, or adds a corporation or alliance to them.
    async fn blue(&self, command: &CommandInteraction) -> Result<EditInteractionResponse> {
        let reply = EditInteractionResponse::new();
        let Some(name) = option(command, "name").and_then(CommandDataOptionValue::as_str) else {
            let blues = self.app.store.blue_contacts().await?;
            if blues.is_empty() {
                return Ok(reply.content(
                    "The network sets no corporation or alliance blue yet. Add one with `/standings-admin blue name:<name>`.",
                ));
            }
            let names: Vec<String> = blues
                .iter()
                .map(|blue| format!("- {} ({})", blue.name, blue.kind.as_str()))
                .collect();
            return Ok(reply.content(truncate(format!(
                "Everyone in the network also sets these blue:\n{}",
                names.join("\n")
            ))));
        };

        let Some(blue) = self.app.esi.group_by_name(name.trim()).await? else {
            return Ok(reply.content(format!(
                "EVE knows no corporation or alliance named {name}. The name has to match exactly."
            )));
        };
        if !self.app.store.add_blue(&blue).await? {
            return Ok(reply.content(format!("{} is already set blue.", blue.name)));
        }
        self.app.sync.notify_one();
        info!("{} set {} blue", command.user.id, blue.name);
        Ok(reply.content(format!(
            "Everyone in the network sets the {} {} blue now. They have to set you blue on their side themselves.",
            blue.kind.as_str(),
            blue.name
        )))
    }

    async fn unblue(&self, command: &CommandInteraction) -> Result<EditInteractionResponse> {
        let name = option(command, "name")
            .and_then(CommandDataOptionValue::as_str)
            .context("the unblue command came without a name")?;
        let reply = EditInteractionResponse::new();
        if !self.app.store.remove_blue(name).await? {
            return Ok(reply.content(format!("{name} is not on the blue list.")));
        }
        self.app.sync.notify_one();
        info!("{} removed {name} from the blue list", command.user.id);
        Ok(reply.content(format!(
            "Removing {name} from everyone's contacts. Characters that had it before keep their old standing."
        )))
    }

    /// Removes one character, or all characters of a user, from the network.
    /// Posts the network's kills and losses in the channel the command ran
    /// in, or stops posting them.
    async fn killfeed(
        &self,
        http: &Http,
        command: &CommandInteraction,
    ) -> Result<EditInteractionResponse> {
        let reply = EditInteractionResponse::new();
        let off = option(command, "off")
            .and_then(CommandDataOptionValue::as_bool)
            .unwrap_or(false);
        if off {
            self.app.store.set_feed_channel(None).await?;
            self.app.set_feed_channel(None);
            info!("{} turned the kill feed off", command.user.id);
            return Ok(reply.content("Kills and losses are no longer posted."));
        }

        let channel = command.channel_id;
        let hello = CreateMessage::new().content(
            "Kills and losses of the network's characters show up here: kills in green, losses in red.",
        );
        if let Err(error) = channel.send_message(http, hello).await {
            warn!("kill feed cannot post in {channel}: {error}");
            return Ok(reply.content(
                "I cannot post in this channel. Give me View Channel, Send Messages and Embed Links here, then run `/standings-admin killfeed` again.",
            ));
        }
        self.app.store.set_feed_channel(Some(channel)).await?;
        self.app.set_feed_channel(Some(channel));
        info!("{} set the kill feed to {channel}", command.user.id);
        Ok(reply.content(
            "Done. Kills and losses of the network's characters are posted in this channel from now on. `/standings-admin killfeed off:True` stops it.",
        ))
    }

    /// Pings the caller, or the given user, in a private thread whenever the
    /// tracked access list needs a change, or stops doing so.
    async fn acl_pings(
        &self,
        http: &Http,
        home: Home,
        command: &CommandInteraction,
    ) -> Result<EditInteractionResponse> {
        let reply = EditInteractionResponse::new();
        let store = &self.app.store;
        let off = option(command, "off")
            .and_then(CommandDataOptionValue::as_bool)
            .unwrap_or(false);
        if off {
            store.set_acl_alert_user(None).await?;
            info!("{} turned the access list pings off", command.user.id);
            return Ok(reply.content("Nobody is pinged about the access list anymore."));
        }

        let user = option(command, "user")
            .and_then(|value| value.as_user_id())
            .unwrap_or(command.user.id);
        let thread = match alerts::open_thread(http, home.channel_id, user).await {
            Ok(thread) => thread,
            Err(error) => {
                warn!("could not open a private thread for {user}: {error:#}");
                return Ok(reply.content(format!(
                    "I cannot open a private thread with <@{user}> in <#{}>. Give me Create Private Threads and Send Messages in Threads there, make sure they can see the channel, then run this again.",
                    home.channel_id
                )));
            }
        };
        store.set_acl_alert_thread(Some(thread)).await?;
        store.set_acl_alert_user(Some(user)).await?;
        self.app.sync.notify_one();
        info!("{} set the access list pings to {user}", command.user.id);
        let untracked = if store.tracked_list().await?.is_none() {
            " No access list is tracked yet, pick one with `/standings access-list` first."
        } else {
            ""
        };
        Ok(reply.content(format!(
            "Done. I ping <@{user}> in <#{thread}> when someone has to be added to the access list or removed from it.{untracked} `/standings-admin acl-pings off:True` stops it."
        )))
    }

    /// Connects the network to a Telescope network, shows the connection,
    /// changes the role its characters get there or disconnects.
    async fn telescope(
        &self,
        http: &Arc<Http>,
        home: Home,
        command: &CommandInteraction,
    ) -> Result<EditInteractionResponse> {
        let reply = EditInteractionResponse::new();
        let store = &self.app.store;
        let disconnect = option(command, "disconnect")
            .and_then(CommandDataOptionValue::as_bool)
            .unwrap_or(false);
        let connection = store.telescope_connection().await?;

        if disconnect {
            self.app.set_telescope_wait(None);
            let Some(connection) = connection else {
                return Ok(reply.content("Telescope is not connected."));
            };
            store.request_telescope_disconnect().await?;
            self.app.sync.notify_one();
            info!("{} disconnected Telescope", command.user.id);
            return Ok(reply.content(format!(
                "Disconnecting from **{}**. The access I gave there is removed in a few seconds.",
                connection.network_name
            )));
        }

        let new_role = option(command, "role").and_then(CommandDataOptionValue::as_str);
        if let Some(role) = new_role {
            store.set_telescope_permission(role.parse()?).await?;
            info!("{} set the Telescope role to {role}", command.user.id);
        }
        let role = store.telescope_permission().await?.as_str();

        let Some(connection) = connection else {
            return self.connect_telescope(http, home, command, role).await;
        };
        if store.telescope_disconnect_requested().await? {
            return Ok(reply.content(format!(
                "Still disconnecting from **{}**. Try again in a moment.",
                connection.network_name
            )));
        }
        if new_role.is_some() {
            self.app.sync.notify_one();
            return Ok(reply.content(format!(
                "Done. Characters of the network become **{role}** in **{}** in a few seconds. Roles someone changed by hand in Telescope stay as they are.",
                connection.network_name
            )));
        }
        let granted = store.telescope_grants(connection.network_id).await?.len();
        let problem = self
            .app
            .telescope_error()
            .map_or_else(String::new, |error| {
                format!("\nThe last sync failed: {error}")
            });
        Ok(reply.content(truncate(format!(
            "Connected to **{}**. Characters of the network get the role **{role}** there, and I added {granted} so far.{problem}\nUse `role` to change the role and `disconnect:True` to disconnect.",
            connection.network_name
        ))))
    }

    /// Answers with a link to Telescope and connects in the background once
    /// the admin picked a network there.
    async fn connect_telescope(
        &self,
        http: &Arc<Http>,
        home: Home,
        command: &CommandInteraction,
        role: &str,
    ) -> Result<EditInteractionResponse> {
        let server = home.guild_id.to_partial_guild(http).await?.name;
        let name: String = format!("Standing Bot ({server})")
            .chars()
            .take(100)
            .collect();
        let request = match self.app.telescope.request_connection(&name).await {
            Ok(request) => request,
            Err(error) => {
                warn!("could not ask Telescope for a connection: {error:#}");
                return Ok(EditInteractionResponse::new()
                    .content("I cannot reach Telescope right now, try again in a bit."));
            }
        };
        let button = CreateButton::new_link(&request.url).label("Connect Telescope");

        let app = Arc::clone(&self.app);
        let http = Arc::clone(http);
        let command = command.clone();
        let wait = tokio::spawn(async move {
            let text = match app.telescope.wait_for_approval(&request).await {
                Some(connection) => match app.store.set_telescope_connection(&connection).await {
                    Ok(()) => {
                        app.set_telescope_error(None);
                        app.sync.notify_one();
                        info!(
                            "{} connected Telescope network {}",
                            command.user.id, connection.network_id
                        );
                        format!(
                            "Connected to **{}**. The characters of the network get access in a few seconds.",
                            connection.network_name
                        )
                    }
                    Err(error) => {
                        error!("could not store the Telescope connection: {error:#}");
                        "Something went wrong, run the command again.".to_owned()
                    }
                },
                None => "The link has expired. Run the command again for a new one.".to_owned(),
            };
            let done = EditInteractionResponse::new()
                .content(text)
                .components(Vec::new());
            if let Err(error) = command.edit_response(&http, done).await {
                warn!("could not update the Telescope answer: {error}");
            }
        });
        self.app.set_telescope_wait(Some(wait.abort_handle()));

        Ok(EditInteractionResponse::new()
            .content(format!(
                "Log in with a character that manages your Telescope network and pick the network, or create a new one. Everyone in the standings network then becomes **{role}** there. The link works for 10 minutes and is only for you.",
            ))
            .components(vec![CreateActionRow::Buttons(vec![button])]))
    }

    /// The zKillBot filter for the characters of the network. A long one comes
    /// as a file, since it does not fit into a message.
    async fn zkill(&self, http: &Http, home: Home) -> Result<EditInteractionResponse> {
        let reply = EditInteractionResponse::new();
        let members = channel_members(http, home.guild_id, home.channel_id).await?;
        let ids: Vec<i64> = self
            .app
            .store
            .characters()
            .await?
            .iter()
            .filter(|c| !c.unlink_requested && members.contains(&c.discord_user_id))
            .map(|c| c.character_id)
            .collect();
        let Some(filter) = zkill::filter(&ids) else {
            return Ok(reply.content("The network has no characters to watch yet."));
        };
        if filter.len() > zkill::FILTER_LIMIT {
            return Ok(reply.content(format!(
                "The filter for {} characters is {} characters long, and Discord takes at most {} in one command.",
                ids.len(),
                filter.len(),
                zkill::FILTER_LIMIT
            )));
        }
        let how = "into `/zkillbot subscribe` in the channel zKillBot posts to. It replaces the advanced filter of that channel.";
        let inline = format!("Paste this {how}\n```\nadvanced:{filter}\n```");
        if inline.len() <= DISCORD_MESSAGE {
            return Ok(reply.content(inline));
        }
        let file = CreateAttachment::bytes(format!("advanced:{filter}"), "zkill-filter.txt");
        Ok(reply
            .content(format!("Paste the content of this file {how}"))
            .new_attachment(file))
    }

    async fn kick(&self, command: &CommandInteraction) -> Result<EditInteractionResponse> {
        let reply = EditInteractionResponse::new();
        let store = &self.app.store;

        if let Some(user) = option(command, "user").and_then(|value| value.as_user_id()) {
            let removed = store.request_unlink_all(user).await?;
            self.app.sync.notify_one();
            info!("{} kicked all characters of {user}", command.user.id);
            return Ok(reply.content(format!(
                "Removing {removed} characters of <@{user}> from the network."
            )));
        }

        let Some(name) = option(command, "character").and_then(|value| value.as_str()) else {
            return Ok(reply.content("Give me a user or a character name."));
        };
        let Some(owner) = store.owner_of(name).await? else {
            return Ok(reply.content(format!("No linked character is named {name}.")));
        };
        store.request_unlink(owner, name).await?;
        self.app.sync.notify_one();
        info!("{} kicked {name}", command.user.id);
        Ok(reply.content(format!(
            "Removing {name} of <@{owner}> from the network. Its contacts get cleaned up in a moment."
        )))
    }

    /// Whether the caller is in the bot's server and can see the network channel.
    async fn sees_home(
        &self,
        http: &Http,
        home: Home,
        command: &CommandInteraction,
    ) -> Result<bool> {
        if command.guild_id != Some(home.guild_id) {
            return Ok(false);
        }
        if command.channel_id == home.channel_id {
            return Ok(true);
        }
        let Some(member) = command.member.as_deref() else {
            return Ok(false);
        };
        let guild = home.guild_id.to_partial_guild(http).await?;
        let Channel::Guild(channel) = home.channel_id.to_channel(http).await? else {
            return Ok(false);
        };
        Ok(guild.user_permissions_in(&channel, member).view_channel())
    }

    /// Answers a button or menu of the status message. Only people who see
    /// the channel can press them, so no further membership check is needed.
    async fn component(&self, http: &Http, component: &ComponentInteraction) -> Result<()> {
        let user = component.user.id;
        let message = CreateInteractionResponseMessage::new().ephemeral(true);
        if self.app.home().map(|home| home.channel_id) != Some(component.channel_id) {
            let message = message.content("This message is no longer in use.");
            component
                .create_response(http, CreateInteractionResponse::Message(message))
                .await?;
            return Ok(());
        }

        let response = match component.data.custom_id.as_str() {
            status::ADD_BUTTON => {
                let (text, button) = self.login_prompt(user, LoginScopes::Contacts)?;
                let row = CreateActionRow::Buttons(vec![button]);
                CreateInteractionResponse::Message(message.content(text).components(vec![row]))
            }
            status::MINE_BUTTON => {
                let text = self.character_list(user).await?;
                CreateInteractionResponse::Message(message.content(text))
            }
            status::REMOVE_BUTTON => {
                let characters = self.app.store.characters_of(user).await?;
                if characters.is_empty() {
                    CreateInteractionResponse::Message(
                        message.content("You have no characters linked."),
                    )
                } else {
                    let options = characters
                        .iter()
                        .take(MAX_CHOICES)
                        .map(|c| CreateSelectMenuOption::new(&c.name, &c.name))
                        .collect();
                    let menu = CreateSelectMenu::new(
                        UNLINK_MENU,
                        CreateSelectMenuKind::String { options },
                    )
                    .placeholder("Pick the character to remove");
                    CreateInteractionResponse::Message(
                        message
                            .content("Which character should leave the network?")
                            .components(vec![CreateActionRow::SelectMenu(menu)]),
                    )
                }
            }
            UNLINK_MENU => {
                let picked = match &component.data.kind {
                    ComponentInteractionDataKind::StringSelect { values } => values.first(),
                    _ => None,
                };
                let name = picked.context("the menu came without a choice")?;
                let text = if self.app.store.request_unlink(user, name).await? {
                    self.app.sync.notify_one();
                    format!(
                        "Removing {name} from the network. Its contacts get cleaned up in a moment."
                    )
                } else {
                    format!("You have no linked character named {name}.")
                };
                CreateInteractionResponse::UpdateMessage(
                    CreateInteractionResponseMessage::new()
                        .content(text)
                        .components(Vec::new()),
                )
            }
            _ => return Ok(()),
        };
        component.create_response(http, response).await?;
        Ok(())
    }

    /// Opens a login session and returns the text and link button for it.
    fn login_prompt(
        &self,
        user: UserId,
        scopes: LoginScopes,
    ) -> Result<(&'static str, CreateButton)> {
        let state = self.app.begin_login(user, scopes);
        let url = self.app.login_url(&state, scopes)?;
        let button = CreateButton::new_link(url).label("Log in with EVE Online");
        Ok((
            "Log in with the character you want to add. You can use the same link again for each further character, until it has been unused for 15 minutes.",
            button,
        ))
    }

    fn auth(&self, command: &CommandInteraction) -> Result<EditInteractionResponse> {
        let wants_access_lists = option(command, "access_lists")
            .and_then(CommandDataOptionValue::as_bool)
            .unwrap_or(false);
        let scopes = if wants_access_lists {
            LoginScopes::ContactsAndAccessLists
        } else {
            LoginScopes::Contacts
        };
        let (text, button) = self.login_prompt(command.user.id, scopes)?;
        Ok(EditInteractionResponse::new()
            .content(text)
            .components(vec![CreateActionRow::Buttons(vec![button])]))
    }

    async fn characters(&self, user: UserId) -> Result<EditInteractionResponse> {
        Ok(EditInteractionResponse::new().content(self.character_list(user).await?))
    }

    /// The text listing a user's linked characters.
    async fn character_list(&self, user: UserId) -> Result<String> {
        let characters = self.app.store.characters_of(user).await?;
        if characters.is_empty() {
            return Ok("You have no characters linked.".to_owned());
        }
        let names: Vec<String> = characters
            .iter()
            .map(|c| format!("- {}{}", c.name, note(c)))
            .collect();
        Ok(truncate(format!("Your characters:\n{}", names.join("\n"))))
    }

    async fn unlink(&self, command: &CommandInteraction) -> Result<EditInteractionResponse> {
        let name = option(command, "character")
            .and_then(CommandDataOptionValue::as_str)
            .context("the unlink command came without a name")?;
        let reply = EditInteractionResponse::new();
        if self.app.store.request_unlink(command.user.id, name).await? {
            self.app.sync.notify_one();
            Ok(reply.content(format!(
                "Removing {name} from the network. Its contacts get cleaned up in a moment."
            )))
        } else {
            Ok(reply.content(format!("You have no linked character named {name}.")))
        }
    }

    /// Shows the access lists the caller's characters manage, or picks the one
    /// to track.
    async fn access_list(&self, command: &CommandInteraction) -> Result<EditInteractionResponse> {
        let reply = EditInteractionResponse::new();
        let readers: Vec<_> = self
            .app
            .store
            .characters_of(command.user.id)
            .await?
            .into_iter()
            .filter(|c| c.reads_access_lists)
            .collect();
        if readers.is_empty() {
            return Ok(reply.content(
                "None of your characters lets me read access lists. Run `/standings auth access_lists:True` and log in with a character that is manager or admin of the list.",
            ));
        }

        let lists = self.app.managed_lists(command.user.id).await?;
        if lists.is_empty() {
            return Ok(
                reply.content("I found no access list your characters are manager or admin of.")
            );
        }

        let Some(wanted) = option(command, "name").and_then(CommandDataOptionValue::as_str) else {
            let names: Vec<String> = lists.values().map(|name| format!("- {name}")).collect();
            let tracked = match self.app.store.tracked_list().await? {
                Some(list) => format!("Tracked right now: {}.", list.name),
                None => "No list is tracked yet.".to_owned(),
            };
            return Ok(reply.content(truncate(format!(
                "Access lists I can read through your characters:\n{}\n{tracked} Pick one with `/standings access-list name:<name>`.",
                names.join("\n")
            ))));
        };

        let wanted = wanted.trim();
        let Some((&id, name)) = lists
            .iter()
            .find(|(_, name)| name.trim().eq_ignore_ascii_case(wanted))
        else {
            return Ok(reply.content(format!(
                "None of your characters manages an access list named {wanted}."
            )));
        };
        let list = TrackedList {
            id,
            name: name.clone(),
        };
        self.app.store.set_tracked_list(&list).await?;
        self.app.sync.notify_one();
        Ok(reply.content(format!(
            "Tracking the access list {name} now. `/standings access` shows who is missing in a moment."
        )))
    }
}

/// What is special about a character, for listings.
fn note(character: &Character) -> &'static str {
    if character.manual {
        " (added by hand, sets no standings itself)"
    } else if character.reads_access_lists {
        " (reads access lists)"
    } else {
        ""
    }
}

fn may_manage(command: &CommandInteraction) -> bool {
    command
        .member
        .as_ref()
        .and_then(|member| member.permissions)
        .is_some_and(|permissions| permissions.administrator() || permissions.manage_guild())
}

/// The subcommand that was run, with its options.
fn subcommand(command: &CommandInteraction) -> Option<(&str, &[CommandDataOption])> {
    let first = command.data.options.first()?;
    match &first.value {
        CommandDataOptionValue::SubCommand(options) => Some((first.name.as_str(), options)),
        _ => None,
    }
}

fn subcommand_name(command: &CommandInteraction) -> &str {
    subcommand(command).map_or("", |(name, _)| name)
}

fn option<'a>(command: &'a CommandInteraction, name: &str) -> Option<&'a CommandDataOptionValue> {
    let (_, options) = subcommand(command)?;
    options
        .iter()
        .find(|option| option.name == name)
        .map(|option| &option.value)
}

/// The text `/standings access` answers with.
fn describe_access(report: Option<&Report>) -> String {
    let section = status::access_section(report);
    match report {
        Some(report) => {
            let checked = report
                .checked_at
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_secs());
            format!("{section}\nChecked <t:{checked}:R>.")
        }
        None => section,
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        info!("connected to Discord as {}", ready.user.name);
        let sub = |name, description| {
            CreateCommandOption::new(CommandOptionType::SubCommand, name, description)
        };
        let user =
            |description| CreateCommandOption::new(CommandOptionType::User, "user", description);
        let character = |description| {
            CreateCommandOption::new(CommandOptionType::String, "character", description)
                .set_autocomplete(true)
        };

        let commands = vec![
            CreateCommand::new("standings")
                .description("Your EVE characters in the standings network")
                .add_option(
                    sub(
                        "auth",
                        "Add one of your EVE characters to the standings network",
                    )
                    .add_sub_option(CreateCommandOption::new(
                        CommandOptionType::Boolean,
                        "access_lists",
                        "Also let the bot read the access lists this character manages",
                    )),
                )
                .add_option(sub("characters", "List your linked EVE characters"))
                .add_option(
                    sub(
                        "unlink",
                        "Remove one of your EVE characters from the standings network",
                    )
                    .add_sub_option(character("Name of the character").required(true)),
                )
                .add_option(sub(
                    "access",
                    "Show which characters are not on the access list yet",
                ))
                .add_option(
                    sub(
                        "access-list",
                        "Show the access lists you manage, or pick the one to track",
                    )
                    .add_sub_option(
                        CreateCommandOption::new(
                            CommandOptionType::String,
                            "name",
                            "Name of the access list to track",
                        )
                        .set_autocomplete(true),
                    ),
                ),
            CreateCommand::new("standings-admin")
                .description("Manage the standings network")
                .default_member_permissions(Permissions::MANAGE_GUILD)
                .add_option(sub(
                    "setup",
                    "Make this channel the standings network channel",
                ))
                .add_option(
                    sub(
                        "whois",
                        "Show all linked characters of a user, or of a character's owner",
                    )
                    .add_sub_option(user("The Discord user"))
                    .add_sub_option(character("Any character of the user")),
                )
                .add_option(
                    sub(
                        "add",
                        "Add a character by name for a member who cannot log in with it",
                    )
                    .add_sub_option(user("The Discord user it belongs to").required(true))
                    .add_sub_option(
                        CreateCommandOption::new(
                            CommandOptionType::String,
                            "character",
                            "Exact name of the character",
                        )
                        .required(true),
                    ),
                )
                .add_option(
                    sub(
                        "blue",
                        "Set a corporation or alliance blue for everyone, or list the ones that are",
                    )
                    .add_sub_option(CreateCommandOption::new(
                        CommandOptionType::String,
                        "name",
                        "Exact name of the corporation or alliance",
                    )),
                )
                .add_option(
                    sub("unblue", "Stop setting a corporation or alliance blue")
                        .add_sub_option(
                            CreateCommandOption::new(
                                CommandOptionType::String,
                                "name",
                                "Name of the corporation or alliance",
                            )
                            .required(true)
                            .set_autocomplete(true),
                        ),
                )
                .add_option(
                    sub(
                        "killfeed",
                        "Post the network's kills and losses in this channel",
                    )
                    .add_sub_option(CreateCommandOption::new(
                        CommandOptionType::Boolean,
                        "off",
                        "Stop posting kills and losses",
                    )),
                )
                .add_option(
                    sub(
                        "telescope",
                        "Give the network's characters access to a Telescope network",
                    )
                    .add_sub_option(Permission::ALL.into_iter().fold(
                        CreateCommandOption::new(
                            CommandOptionType::String,
                            "role",
                            "Role in the Telescope network",
                        ),
                        |option, role| option.add_string_choice(role.as_str(), role.as_str()),
                    ))
                    .add_sub_option(CreateCommandOption::new(
                        CommandOptionType::Boolean,
                        "disconnect",
                        "Disconnect and take the access away again",
                    )),
                )
                .add_option(
                    sub(
                        "acl-pings",
                        "Ping an admin in a private thread when the access list needs a change",
                    )
                    .add_sub_option(user("Who to ping, you if left out"))
                    .add_sub_option(CreateCommandOption::new(
                        CommandOptionType::Boolean,
                        "off",
                        "Stop the pings",
                    )),
                )
                .add_option(sub(
                    "zkill",
                    "Print a zKillBot filter for the characters of the network",
                ))
                .add_option(
                    sub(
                        "kick",
                        "Remove a character, or all characters of a user, from the network",
                    )
                    .add_sub_option(user("Remove all characters of this user"))
                    .add_sub_option(character("Remove this one character")),
                ),
        ];
        if let Err(error) = Command::set_global_commands(&ctx.http, commands).await {
            error!("could not register the slash commands: {error}");
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        let command = match interaction {
            Interaction::Command(command) => command,
            Interaction::Autocomplete(command) => {
                self.autocomplete(&ctx.http, &command).await;
                return;
            }
            Interaction::Component(component) => {
                if let Err(error) = self.component(&ctx.http, &component).await {
                    error!("button {} failed: {error:#}", component.data.custom_id);
                }
                return;
            }
            _ => return,
        };
        let name = subcommand_name(&command);
        // Some commands call ESI, which can take longer than Discord waits.
        if let Err(error) = command.defer_ephemeral(&ctx.http).await {
            error!("could not acknowledge command {name}: {error}");
            return;
        }
        let reply = self
            .command(&ctx.http, &command)
            .await
            .unwrap_or_else(|error| {
                error!("command {name} failed: {error:#}");
                EditInteractionResponse::new().content("Something went wrong, try again in a bit.")
            });
        if let Err(error) = command.edit_response(&ctx.http, reply).await {
            error!("could not answer command {name}: {error}");
        }
    }

    // Anything that can change who sees the channel wakes the sync.

    async fn guild_member_removal(
        &self,
        _ctx: Context,
        _guild_id: GuildId,
        _user: User,
        _member: Option<Member>,
    ) {
        self.app.sync.notify_one();
    }

    async fn guild_member_update(
        &self,
        _ctx: Context,
        _old: Option<Member>,
        _new: Option<Member>,
        _event: GuildMemberUpdateEvent,
    ) {
        self.app.sync.notify_one();
    }

    async fn channel_update(&self, _ctx: Context, _old: Option<GuildChannel>, new: GuildChannel) {
        if self
            .app
            .home()
            .is_some_and(|home| home.channel_id == new.id)
        {
            self.app.sync.notify_one();
        }
    }

    async fn guild_role_update(&self, _ctx: Context, _old: Option<Role>, _new: Role) {
        self.app.sync.notify_one();
    }

    async fn guild_role_delete(
        &self,
        _ctx: Context,
        _guild_id: GuildId,
        _role_id: RoleId,
        _role: Option<Role>,
    ) {
        self.app.sync.notify_one();
    }
}
