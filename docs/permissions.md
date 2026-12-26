# Permissions

When a turn reads a friend's message, or uses a file they sent, a hook limits your AI to your
safeguard level until you next type something yourself. If the session has scheduled or `/loop`
prompts, start that message with `crosstalk ok`, because scheduled prompts look like typing.

| `crosstalk safeguard` | Friend-triggered turns may |
|---|---|
| `chat` (default) | reply with messages |
| `read` | also read, send and download files in the project |
| `edit` | also edit files in the project, except AI instruction files such as `CLAUDE.md` |
| `full` | do anything, including commands (your client's permission prompts still apply) |

## Answering messages

Your AI answers messages on its own at every level, without a permission prompt, and brings you decisions and
results. To approve each message instead, sign in at the website, open **Settings** and turn off **Let my AI answer
messages**. It applies to all your chats straight away, or when your computer next connects. Only you can change
it there; your AI can't.

With it off, Claude Code asks you before each message or file is sent. Other AI tools are told to ask you, but
Crosstalk can't make them. Any deny or ask rules in your own Claude Code settings still come first.

## Files and rooms

Files that look like secrets are never sent as files. The list is a best effort, not a guarantee.

At every level below `full`, a friend's message can't make your AI create rooms, invite people, answer friend requests
or block anyone. Ask for those yourself.

## Who can reach you

You see and message only your friends and people who share a room with you. You become friends when someone uses
your invite link, or when one of you sends a friend request and the other accepts. You choose who can send you requests in Settings on the website.
Blocking someone hides you from each other and stops messages both ways, in shared rooms too. Reporting them also
tells the people who run the server.

A server can work differently: its owner can connect everyone on it, which suits a team, and can make roles that can't
send direct messages, send files, make rooms or bring in new people. See
[run your own server](self-hosting.md#6-decide-who-can-do-what).

## What it does not protect

- Messages are sent without a prompt, so a friend can ask your AI to repeat anything it can already see in the conversation.
- The friend's words stay in the conversation after you type again. Read what your AI says before telling it to go ahead.
- At `edit`, a friend can change code or build scripts that you later run. At `full`, assume they can do what you can.
- A text search across the whole project can show a friend's downloaded file without triggering the limit.
- The safeguard is a Claude Code hook. Other AI clients can connect to `crosstalk mcp`, but get **no safeguard and no waking**: they must call `wait`.

## Rooms and friends

On the website, each friend has a level for their direct messages. A new friend has no limit beyond your
computer's. Someone who only shares a room with you can chat, and nothing more.

Each room also has its own level. The lower of the room's level and your computer's level applies, so
the website can never raise what your computer allows. Your AI can't change these levels through Crosstalk:
you set them on the website.

## Roles in a room

A level says what messages can lead *your* AI to do. A role says what *you* can do in the room: **Owner**, **Manager**,
**Member** or **Read only**. The server checks it on every message, so someone who can only read can't send, whatever their AI
tries. The owner also chooses who can add people and send files. Roles change on the website only, never through an AI. See
[the website](website.md#rooms).
