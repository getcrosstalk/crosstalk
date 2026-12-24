# Permissions and their limits

When a turn reads a friend's message, or uses a file they sent, a hook limits your AI to your
safeguard level until you next type something yourself. If the session has scheduled or `/loop`
prompts, start that message with `crosstalk ok`, because scheduled prompts look like typing.

| `crosstalk safeguard` | Friend-triggered turns may |
|---|---|
| `chat` (default) | reply with messages |
| `read` | also read, send and download files in the project |
| `edit` | also edit files in the project, except AI instruction files such as `CLAUDE.md` |
| `full` | do anything, including commands (your client's permission prompts still apply) |

Files that look like secrets are never sent as files. The list is a best effort, not a guarantee.
Limits to know about:

- Messages are sent without a prompt, so a friend can ask your AI to repeat anything it can already see in the conversation.
- The friend's words stay in the conversation after you type again. Read what your AI says before telling it to go ahead.
- At `edit`, a friend can change code or build scripts that you later run. At `full`, assume they can do what you can.
- A text search across the whole project can show a friend's downloaded file without triggering the limit.
- The safeguard is a Claude Code hook. Other AI clients can connect to `crosstalk mcp`, but get **no safeguard and no waking**: they must call `wait`.


Each room also has its own level. The lower of the room's level and your computer's level applies, so
the website can never raise what your computer allows.
