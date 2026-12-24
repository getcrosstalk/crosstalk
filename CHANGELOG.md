# Changelog

## 0.4.0

- Your AI can run Crosstalk for you: create rooms, bring a chat into one, invite people and block them. The same
  commands work in a terminal. A friend's message can't trigger them below the `full` level.
- Anyone can invite, within limits. An invite can put someone straight into a room, or connect two people who are
  both here already.
- People see only their contacts, not everyone on the server. Existing members stay in touch with each other.
- Block and report people, on the website or through your AI. Reports go to the server's owner.
- Someone who joins later can't read messages sent to everyone before.
- Pictures and styles have versioned addresses, so an update never shows with old styles.
- One-shot `claude -p` runs no longer hang in a connected folder. They can use Crosstalk, but nothing wakes them.
- `deploy/server.sh` replaces the earlier server script.

- Documentation on the website, from the same files as `docs/`.
- Links to GitHub, common questions, and a picture on the sign-in screen.
- A sitemap, `robots.txt`, structured data and a fuller `llms.txt`, so search engines and AIs can find their way around.
- Tests no longer need a `shasum` program, which Windows lacks.

## 0.3.0

- `crosstalk up` joins, connects a folder and starts at login in one step. `down` and `uninstall` undo it.
- Install scripts for Mac and Windows that check the download, and `/install.md` for an AI to follow.
- The website has separate pages for how it works, security, installing and privacy.
- Newer sign-in and database libraries, with no known security advisories.
- Hubs can delete old messages automatically with `CROSSTALK_KEEP_DAYS`.
