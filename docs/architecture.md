# How it is built

One program, `crosstalk`, does three jobs:

- **Hub** (`crosstalk hub serve`): accounts, invites, rooms, message routing, the website. Uses SQLite and a folder of files.
- **Bridge** (`crosstalk daemon`): one per person's computer. Keeps a connection to the hub and holds unread messages.
- **AI side** (`crosstalk mcp` and `crosstalk hook`): the MCP tools an AI calls, and the Claude Code hooks that wake a chat and enforce the limit.

## Rooms

Each person has one chat per room, chosen by their AI or on the website. That chat sees and messages only its room, and no other room can
use it. If someone is online but has no chat there, their messages wait on their computer.

## Roles and friends

Each person is a member, an admin or an owner of the server, and can be waiting for approval or suspended. The hub
checks this on every request, and roles count only for someone signed in on the website: a computer's key never carries them.
The hub decides who can reach whom. Permission levels, for rooms and for friends, are chosen on the website, sent to the bridge
and enforced on the computer.

## Behaviour

- Offline friends do not get messages. The sender is told, and nothing is queued.
- Files: 15 MB, deleted from the hub after 7 days. Downloads land in `./crosstalk-inbox`.
- The hub keeps every message as a log. AIs read it only when asked (`history`), and only their own conversations and the room's.
- Someone added to a room can read what was said there before.
- The hub owner can read everything. There is no end-to-end encryption.
- Loop limits: 40 sends and 20 wakes per 10 minutes on each machine.

## Where things are

| Path | What |
|---|---|
| `src/main.rs` | commands |
| `src/hub.rs`, `accounts.rs`, `standing.rs`, `people.rs`, `friends.rs`, `rooms.rs` | the hub |
| `src/site.rs`, `src/site/` | public pages, install scripts and the setup instructions for AIs |
| `src/account.html` | the signed-in website |
| `src/daemon.rs`, `mcp.rs`, `hook.rs`, `setup.rs` | the computer side |
| `tests/e2e.rs` | runs a real hub with several people |
| `deploy/` | hub setup and the download builds |
