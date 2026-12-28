# Contributing

Issues, test results, documentation, and code are welcome. State the receiver USB ID, controller model and firmware if known, kernel version, ruxone-us version, and exact steps for a reproducible report. Redact serial numbers, MAC addresses, and personal paths from public logs.

## Hardware tests

Have a receiver or controller we have not tested? Follow [docs/testing.md](docs/testing.md) and post the result as a **Hardware test report** issue.

## Pull requests

1. Explain the behavior changed, the evidence for the protocol assumption, and the hardware actually tested. Do not describe fixture-only tests as hardware support.
2. Run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace` (they need the PipeWire development files, see [build tools](docs/testing.md#build-tools)). Include relevant manual controller test results when behavior changes.
3. Add tests for packet bounds, state transitions, or failure recovery where they establish a meaningful invariant. Keep `unsafe` and C shim code small and document its safety contract.
4. Preserve license and copyright notices on ported code. Identify upstream project, source file or commit, and modifications in the PR.
5. This project is itself written with Claude and Codex, so AI help is welcome. Disclose material agent or AI assistance in the PR. The contributor remains responsible for understanding the code, verifying provenance, testing, and responding to review.

## Commit messages

Use [Conventional Commits 1.0.0](https://www.conventionalcommits.org/en/v1.0.0/): `feat(scope): ...`, `fix(scope): ...`, `docs: ...`; mark breaking changes with `!` or a `BREAKING CHANGE:` footer. We follow [SemVer 2.0.0](https://semver.org/spec/v2.0.0.html). Public compatibility includes supported hardware, input codes and ranges, configuration, and installation behavior. During `0.x`, compatible features advance the minor version and fixes advance the patch version; document any breaking change explicitly. The first release is `v0.2.0`; `v1.0.0` requires the broader documented feature milestone.

The changelog is written from the commit messages: `feat`, `fix`, `perf` and `revert` appear with their subject line, so write it for users. Two lines at the end of the message, with the other trailers, say more:

| Line | In the changelog |
| --- | --- |
| `Hardware: unverified`, or no such line | "(hardware-unverified)" |
| `Hardware: tested on a Series S` | "(tested on a Series S)". Only what was really tried |
| `Hardware: none` | Nothing. For a change that hardware cannot affect, such as wording or an installer |
| `Changelog: skip` | The commit is left out. For a fix to something not released yet, such as a review finding |

```text
fix(session): keep the Guide light after a reconnect

Hardware: tested on a Series S
```

Use each of these lines once, after an empty line. A breaking change of any type appears. Merge pull requests with a merge commit: squashing several commits leaves one entry for all of them. To take a change back, write `revert: ...` in place of Git's own `Revert "..."`.

CI checks the messages. Before pushing: `scripts/release.py commits origin/main..HEAD`.

## Files

Do not commit firmware, unredacted captures, or generated build output. Hardware experiments require a deliberate session with a captured baseline and recovery plan. Record redacted physical results separately from source assumptions and fixture tests in [docs/compatibility.md](docs/compatibility.md).

Markdown files have one line per paragraph or list item, without line wrapping. `scripts/lint-md.sh` checks them and `scripts/lint-md.sh --fix` corrects them. It needs Node.js.
