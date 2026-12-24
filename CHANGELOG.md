# Changelog

## Unreleased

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
