# standing-bot

A Discord bot for EVE Online groups. Everyone who can see one Discord channel links their EVE characters, and the bot makes all of those characters set each other to blue (personal contacts with a standing of 6.7, an odd value so you can tell which contacts the bot set).

- Characters are grouped by Discord account, and one account can link as many as it wants.
- When someone can no longer see the channel (left the server, lost the role), their characters drop out: the others remove them and they remove the others.
- When a character's EVE login stops working, the bot pings the owner in the channel and removes the character.
- Contacts a player already had keep their old standing and get it back when the other side leaves. Contacts the bot created are deleted again.

## Commands

Members use the buttons under the pinned message in the network channel: Add character, My characters and Remove character.

The slash commands do the same and more. They answer privately and work in any channel of the server, which matters if you make the network channel read-only: `/standings` for everyone who can see the network channel, `/standings-admin` for members who can manage the server.

- `/standings-admin setup` makes the channel you run it in the network channel and pins a status message with the buttons there. It does not change the channel's permissions. Running it in another channel moves the network there.
- `/standings auth` gives you a login link. The same link works for each further character, and the page after a login has a button for the next one.
- `/standings characters` lists your linked characters.
- `/standings unlink character:<name>` removes one of them. The name autocompletes from your characters.
- `/standings-admin whois user:<user>` or `/standings-admin whois character:<name>` shows all characters of a user, found directly or through any one of their characters.
- `/standings-admin add user:<user> character:<name>` adds a character by its exact name for a member who cannot log in with it. The rest of the network sets it blue, but the bot cannot set contacts on that character, so its owner has to do that side by hand. A normal login later replaces it.
- `/standings-admin blue name:<name>` makes every character in the network set a corporation or alliance blue, by its exact name. If a corporation and an alliance share the name, the alliance is used. `/standings-admin blue` without a name lists them, and `/standings-admin unblue name:<name>` removes one again. This only works one way: they have to set you blue themselves.
- `/standings-admin killfeed` posts the kills and losses of the network's characters in the channel you run it in, kills in green and losses in red. Running it in another channel moves the feed there, and `/standings-admin killfeed off:True` stops it.
- `/standings-admin telescope` connects a Telescope network, see [Telescope](#telescope).
- `/standings-admin acl-pings` pings you when the tracked access list needs a change, see [Access lists](#access-lists).
- `/standings-admin zkill` prints a [zKillBot](https://zkillboard.github.io/zkillbot/) filter to paste into `/zkillbot subscribe`. It matches the killmails of every character in the network. A long filter comes as a text file.
- `/standings-admin kick character:<name>` removes one character and `/standings-admin kick user:<user>` removes all of a user's characters. The owner can link them again with `/standings auth`, so to keep someone out, take away their access to the channel.
- `/standings access` shows which characters of the network are not on the tracked access list yet.
- `/standings access-list` shows the access lists your characters manage, and `/standings access-list name:<name>` picks the one to track.

## Access lists

The bot can check the network against one in-game access list, for example the one on your structures. ESI can only read access lists, so the bot reports who is missing and a manager adds them in game.

1. Someone whose character is manager or admin of the list runs `/standings auth access_lists:True` and logs in with that character. This asks for one more scope so the bot can read the lists that character manages.
2. The same person runs `/standings access-list` to see the lists and `/standings access-list name:<name>` to pick one.
3. From then on the pinned status message and `/standings access` show what has to change on the list: characters of the network that are missing, sorted by name with their Discord account, and characters that are on the list by name but not in the network.

A character counts as on the list only if it has an entry of its own. One that gets in through its corporation or alliance loses access the moment it leaves, so it is reported as missing, marked "corp only" or "alliance only". A blocked character, corporation or alliance is marked "blocked".

`/standings-admin acl-pings` makes the bot ping you whenever someone new has to be added to the list or removed from it. `user:<user>` picks another admin instead, and `off:True` stops it. One person gets the pings at a time. They come in a private thread in the network channel, which only that person and members with Manage Threads can see. The bot needs Create Private Threads and Send Messages in Threads there.

## Kill feed

After `/standings-admin killfeed` the bot reads zKillboard's live feed (R2Z2) and posts every killmail a character of the network is on: as a loss if the victim is in the network, as a kill if only attackers are. The list of characters follows the network, so there is nothing to keep up to date. The bot needs View Channel, Send Messages and Embed Links in that channel.

After a restart the feed goes on where it stopped, as long as that is less than a day ago. Killmails older than 24 hours are not posted. While the feed is off the bot does not read R2Z2.

R2Z2 limits requests per IP address. If several services on one address read it, put a caching proxy in front and point `R2Z2_URL` at it.

## Telescope

The bot can give the characters of the network access to a [Telescope](https://eve-telescope.com) intel network and take it away when they leave.

1. Run `/standings-admin telescope` and click the button.
2. Log in with a character that is manager of the Telescope network and pick it, or create a new one.

The bot gets a token that only works for the access list of that network, as long as that character manages it.

- `/standings-admin telescope` shows the connection, and why the last sync failed if it did.
- `/standings-admin telescope role:<viewer|member|manager>` sets the role the characters get, `member` by default. A new role also reaches the characters that were added before. `manager` lets everyone in the channel decide who has access.
- `/standings-admin telescope disconnect:True` takes away the access the bot gave and disconnects. Do this before connecting another network.

The bot only touches access it added. Rows someone added in Telescope stay, even when that character leaves the channel. A role changed by hand stays too, until the character leaves. Removing an added character in Telescope does not last, the next sync adds it again: use `/standings-admin kick` or take away the channel.

## Setup

### 1. Discord application

1. Create an application at https://discord.com/developers/applications and add a bot to it.
2. Under Bot, turn on Server Members Intent and copy the token.
3. Invite it with the scopes `bot` and `applications.commands` and the permissions View Channels, Send Messages, Pin Messages, Create Private Threads and Send Messages in Threads.
4. Turn off Public Bot there if you do not want others to invite your instance. One instance serves one server.

### 2. EVE application

1. Create an application at https://developers.eveonline.com.
2. Set the callback URL to your public URL plus `/callback`, for example `https://standings.example.com/callback`.
3. Add the scopes `esi-characters.read_contacts.v1`, `esi-characters.write_contacts.v1` and `esi-access.read_lists.v1`.
4. Copy the client id and the secret.

### 3. Deploy on Coolify

1. New resource, public repository, this repo, build pack Dockerfile.
2. Port 8080, and give it the domain you used for the callback URL.
3. Add a persistent storage volume mounted at `/data`. It holds the SQLite database with the EVE refresh tokens.
4. Set the environment variables below and deploy.
5. In Discord, run `/standings-admin setup` in the channel whose members should form the network.

| Variable | Required | Description |
| --- | --- | --- |
| `DISCORD_TOKEN` | yes | Bot token |
| `EVE_CLIENT_ID` | yes | EVE application client id |
| `EVE_CLIENT_SECRET` | yes | EVE application secret |
| `PUBLIC_URL` | yes | Public URL of the service, for example `https://standings.example.com` |
| `CONTACT` | yes | How CCP can reach you, sent in the ESI user agent: `eve:Character Name`, `discord:username` or an email |
| `STANDING` | no | Standing to set, default `6.7` |
| `BIND_ADDR` | no | Default `0.0.0.0:8080` |
| `DATABASE_PATH` | no | Default `/data/standing-bot.db` in the image |
| `R2Z2_URL` | no | Base URL of zKillboard's killmail feed, default `https://r2z2.zkillboard.com/ephemeral` |
| `TELESCOPE_URL` | no | Default `https://eve-telescope.com` |

### Plain Docker

```sh
cp .env.example .env   # fill it in
docker build -t standing-bot .
docker run -d --env-file .env -p 8080:8080 -v standing-bot-data:/data standing-bot
```

### Local

```sh
cp .env.example .env
cargo run
```

## How it syncs

The bot syncs a few seconds after a login, an unlink, or a member, role or channel change. Every 30 minutes it also compares each character's contacts with ESI and repairs anything a player removed or changed by hand.

EVE allows 1024 contacts per character, so that is the upper limit for the size of the network.

The database stores EVE refresh tokens that can read and write the contacts of the linked characters, and the Telescope token. Keep the volume private.
