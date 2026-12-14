# Contributing to atspi

Thank you for helping improve `atspi`. This guide keeps changes easy to review and the history easy to search.
Setting up git hooks and the commit message template is described in the [README](README.md#contributing).

## Pull requests

### One change per PR

A PR does one thing. Do not mix unrelated changes into it, such as an XML update next to a bug fix.
Smaller PRs are reviewed faster and are easier to bisect later.

* Prefer atomic commits: each commit builds, passes tests and does one thing.
* The commit message must describe everything the commit changes. A vague message like "Update XML files" is too broad.
* Dependency bumps, CI changes and refactors go in their own PRs.

### Unfinished work is not a PR

Opening a PR, including a draft, notifies every maintainer, and each push and review loop adds to their inbox.
Keep work in progress on a branch in your own fork. Open a (non-draft) PR when it is ready for review.
If you want early feedback, ask the maintainers directly or comment on the relevant issue.

### Before you open a PR

Run what CI runs. The full list is in [`.github/workflows/ci.yml`](.github/workflows/ci.yml); the main checks are:

```sh
cargo fmt --all --check
cargo hack --feature-powerset --workspace clippy --benches --examples --tests --no-deps -- -D warnings
cargo test --workspace --no-default-features
cargo test --workspace --no-default-features --features=tokio
cargo doc --workspace --no-deps --document-private-items
cargo deny check licenses
cargo deny check advisories
cargo deny check sources
cargo machete
typos
```

Notes:

* Many tests need a running AT-SPI/D-Bus session bus, so run them on Linux, for example under `dbus-run-session`.
* CI uses nightly Clippy and warnings are errors.
* `cargo deny check advisories` can fail because of advisories that already exist on `main`. If it reports nothing new from your change, mention that in the PR description instead of fixing it there.
* Rust files are indented with tabs (see [`rustfmt.toml`](rustfmt.toml)).
* The minimum supported Rust version is `rust-version` in the workspace [`Cargo.toml`](Cargo.toml). Do not use newer language or library features without raising it in your PR.
* Changes to public API are checked with `cargo semver-checks`. Mark breaking changes (see below).

## Commit messages

We use [Conventional Commits](https://www.conventionalcommits.org/): `<type>(<scope>): <subject>`.
The [`.gitmessage`](.gitmessage) template lists the types and scopes and is the reference.

* Types: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `revert`.
* Scopes (optional): `atspi`, `common`, `conn`, `proxy`, `all`.
* Use the imperative mood and keep the subject under 50 characters.
* Explain what and why in the body, wrapped at 72 characters. Reference issues with `Fixes #123`.
* Mark breaking changes with `!` after the type or scope, or a `BREAKING CHANGE:` footer. Example: `feat(conn)!: discover P2P peers lazily`.

Examples taken from the history:

```
fix(conn): remove match rule on deregister
fix(common): map the AT-SPI null path to ObjectRef::Null in wire conversions
ci: Optimize `test-atspi-p2p` duration.
```

## Use of AI tools

> This section is a proposal for maintainers to confirm; see issue #364.

Contributions made with the help of AI tools or LLM agents are welcome, under the same standards as any other change.

* You are responsible for everything you submit. Read, understand and test it before opening a PR.
* Say so in the PR description if an AI tool wrote a significant part of the change.
* Do not submit unreviewed, bulk or speculative generated changes.
* AI agents working in this repository should follow this guide, keep PRs to one change, and not open PRs on their own initiative.

## Reporting bugs and proposing changes

Search existing issues first. For a bug, include your toolchain version, whether you use the `tokio` feature, and a minimal way to reproduce it.
For larger changes, such as new public API, comment on or open an issue before writing code so that maintainers can weigh in.

## License

By contributing you agree that your work is licensed under the same terms as the project: Apache-2.0 or MIT.
See [`LICENSE-APACHE2.txt`](LICENSE-APACHE2.txt) and [`LICENSE-MIT.txt`](LICENSE-MIT.txt).
