# Contributing

Bug reports and small fixes are welcome. For anything larger, open an issue first so we can agree on it.

    cargo test
    cargo clippy --all-targets -- -D warnings

Both must pass. The tests start real hubs and bridges on your computer in temporary folders. If you
change what is stored or who can see it, update `src/site/privacy.html` in the same pull request.

## Terms for contributions

Crosstalk is under the [PolyForm Shield License 1.0.0](LICENSE.md). You keep the copyright in what you contribute. By opening a
pull request you confirm that:

- you wrote it, or have the right to submit it, and your employer allows it if they could own it
- you have said which parts came from someone else's code, and under which licence
- you give Tobias Jermain, and anyone who later takes over Crosstalk, a permanent, worldwide, free and non-exclusive licence to
  use, change, distribute and sublicense it under any terms, including commercial ones, and to use any patents of yours that it needs

If you change a dependency, run `python3 deploy/notices.py` to update THIRD-PARTY-NOTICES.
