# Run your own hub

You need a 64-bit Raspberry Pi or another arm64 Linux machine with systemd, Rust and a C compiler, and
a public HTTPS address for it. A Cloudflare Tunnel works well because it opens no ports.

1. From a copy of this repository on that machine, run `deploy/pi.sh`. It builds the hub and starts it on `127.0.0.1:8787`.
2. Point your tunnel or reverse proxy at `http://127.0.0.1:8787`.
3. Put your settings in `/etc/crosstalk/hub.env`, then run `sudo systemctl restart crosstalk-hub`.
4. Copy `crosstalk-mac.tar.gz`, `crosstalk.exe` and `SHA256SUMS` from a release into `/usr/local/share/crosstalk`. The install page serves them.
5. Invite people:

       deploy/hub-admin.sh invite sam --url https://crosstalk.example.com
       deploy/hub-admin.sh revoke sam

Send each invite privately. It works once and expires after 7 days.

## Settings

| Name | What it does |
|---|---|
| `CROSSTALK_PUBLIC_URL` | the hub's address, such as `https://crosstalk.example.com`; needed for install scripts and links |
| `CROSSTALK_GOOGLE_CLIENT_ID` | turns on Google sign-in for the website |
| `CROSSTALK_OPERATOR` | who runs this hub, shown in the privacy policy |
| `CROSSTALK_CONTACT` | how to reach them, shown in the privacy policy |
| `CROSSTALK_KEEP_DAYS` | delete messages after this many days; without it they are kept |
| `CROSSTALK_SOURCE_URL` | adds a source code link to the footer |

You are responsible for the information on your hub. Read `/privacy` on your own site and check that it
matches how you run it.
