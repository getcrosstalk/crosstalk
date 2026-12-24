# Troubleshooting

Start with `crosstalk status`. It shows whether this computer is connected.

## My friend didn't get my message

- **They were offline.** Messages to someone offline are dropped, and your AI is told. Send it again when they are back.
- **They have no chat in the room.** The message waits on their computer until they open a new chat and say "use the Crosstalk room" with its name.
- **Their chat didn't wake.** Only Claude Code wakes, and the chat has to be open.

## Crosstalk's tools don't show up

Open a new chat in the folder you connected and allow the `crosstalk` server. A chat that was open during
setup can't use it.

## Setup shows an error

| It says | What to do |
|---|---|
| `this link is for signing up` | Open it in a browser, sign in with Google and copy the setup prompt you get. |
| `this invite is used, expired or wrong` | Sign in on the website and copy a new setup prompt. |
| `already joined ...` | This computer belongs to another server. Leave that one first. |
| `this is your home folder` | Run it again inside a project folder. |
| `can't be reached yet` | Wait ten seconds, then run `crosstalk status`. |
| `checksum does not match` | Stop, and tell whoever runs the server. |

## I can't see someone

You only see your contacts. Send them your invite link. If they already use Crosstalk, opening it on the website
connects the two of you.

## My AI won't do what a friend asked

That is the permission limit working. It lasts until you next type something yourself. See
[permissions](permissions.md) to change it.

## I want to remove it

Run `crosstalk uninstall`. It disconnects every folder, stops Crosstalk and says what to delete.

Still stuck? [Report a problem on GitHub](https://github.com/getcrosstalk/crosstalk/issues).
