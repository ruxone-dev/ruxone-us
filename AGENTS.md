# ruxone-us agent instructions

- ruxone-us is the userspace (libusb) fork of ruxone. It never becomes a kernel module; kernel work belongs in the separate `ruxone` repository.
- Treat xone, xow and xpadneo as references, not proof that any hardware behaviour is correct. Record packet observations and hardware results separately from assumptions. Pay special attention to slim receiver channel selection and reconnect.
- Tested hardware is the `045e:02fe` receiver with Xbox One and Series S controllers, and by one community report the `045e:02e6` receiver with an Elite Series 2 (limits in `docs/compatibility.md`); everything else is hardware-unverified. Do not claim hardware support from unit tests or code review alone.
- Keep transport, radio, GIP protocol and input presentation separate (see `docs/architecture.md`). Use bounded parsing.
- Do not load, unload, bind, unbind, flash or replace an active driver on the host during automated tests. Hardware actions need a deliberate session.
- Keep Microsoft firmware, raw captures, MAC addresses and controller serials out of Git. Preserve upstream notices and record the source and licence of any ported code in `NOTICE.md`.
- For Rust changes run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`. State when hardware behaviour has not been tested.
- Use Conventional Commits. Update `README.md` and `docs/compatibility.md` (runs without a real controller: `docs/tests-without-controllers.md`) whenever support or behaviour changes. The changelog is written from them: end each `feat`, `fix` and `perf` with the line `Hardware: unverified`, `Hardware: none` or `Hardware: tested ...` with what was really tried, and a fix to something unreleased with `Changelog: skip` (`CONTRIBUTING.md`, "Commit messages"). Never edit `CHANGELOG.md` or a version by hand. Developer tools belong in the separate `ruxone-tools` repository, not in this workspace or a driver package.
- If this checkout sits in a project directory with its own `AGENTS.md` (`../AGENTS.md`), follow that file too.
- Markdown: one line per paragraph or list item, no line wrapping. Run `scripts/lint-md.sh --fix` after changing an `.md` file.
