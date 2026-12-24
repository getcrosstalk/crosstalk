# Contributing

Bug reports and small fixes are welcome. For anything larger, open an issue first so we can agree on it.

    cargo test
    cargo clippy --all-targets -- -D warnings

Both must pass. The tests start real hubs and bridges on your computer in temporary folders. If you
change what is stored or who can see it, update `src/site/privacy.html` in the same pull request.

## Terms for contributions

Crosstalk is under [PolyForm Noncommercial 1.0.0](LICENSE.md), and the maintainer may also offer it
under other terms, including paid hosting. By opening a pull request you confirm that:

- you wrote the contribution, or have the right to submit it
- it may be distributed under this project's licence
- the maintainer may also use, change and license it under other terms, including commercial ones

You keep the copyright in what you wrote.
