# Contributing to dovetail

Thank you for helping. The most useful thing you can send is a file `dovetail survey` lands badly, or a join or table role `dovetail relate` gets wrong.

## What you can send

**Send these directly.** They need no discussion first:

- a bug report, with the smallest file or tables that show the problem, and nothing private in them
- a bug fix, with a test that fails without it
- a documentation fix
- a test
- a dataset request or a data error, through the [open-analytics issue forms](https://github.com/meridian-online/open-analytics/issues/new/choose)

**[Open an issue](https://github.com/meridian-online/dovetail/issues/new) first for a new feature.** That includes a new command, a new input format, and a new key in the files dovetail writes. Say what you are trying to do and why, and wait for a maintainer to agree before you write the code. A large feature that arrives without an issue may be closed without a review.

**Report a security problem privately.** The [security policy](https://github.com/meridian-online/.github/blob/main/SECURITY.md) says how.

## Using AI tools

You may use AI tools. We do too. The change is still yours:

- Understand each line you send, and be ready to explain it.
- Run the tests yourself.
- Write the issue or pull request in your own words.
- If a reviewer asks how you used AI, say so.

We close fully automated submissions, and changes their author cannot explain.

## Build and test

You need Rust (CI uses 1.94, with `rustfmt` and `clippy`) and a C++ compiler. You do not need to install DuckDB: the build compiles its own copy, version 2.0.1, so the first build is slow.

While you work, this skips the machine-learning dependencies and is the quickest check of the core library:

```sh
cargo test -p dovetail-core --no-default-features
```

Before you open a pull request, run the main checks:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items
cargo test --workspace
cargo clippy --workspace --all-targets --no-default-features -- -D warnings
cargo test --workspace --no-default-features
```

Some tests skip themselves when FineType's DuckDB extension and model are not on your machine. If you changed how columns are typed or how roles are scored, fetch both and run the tests that need them. The script needs `curl`, Python 3 and the network:

```sh
eval "$(scripts/fetch-finetype.sh /path/to/finetype)"
export DOVETAIL_REQUIRE_PROFILED=1
cargo test -p dovetail-core --test role_eval_harness tier1_
cargo test -p dovetail-core --test unpick_run the_pinned_finetype
```

The XML landing integration tests (`xml_` in `tests/landing.rs`) run automatically when DuckDB's community `webbed` extension is already installed locally and skip when offline with no cached extension, so default `cargo test --workspace` stays hermetic. To download `webbed` and require those tests to run rather than skip (as the scheduled [xml-live](.github/workflows/xml-live.yml) workflow does):

```sh
DOVETAIL_LIVE_WEBBED=1 cargo test -p dovetail-core --no-default-features --test landing xml_
```

dovetail's own DuckDB extension is a separate Cargo workspace, which the main checks do not reach. If you changed it, or what its functions return, also run these in the same shell:

```sh
cargo fmt --manifest-path crates/dovetail-duckdb/Cargo.toml --check
cargo clippy --manifest-path crates/dovetail-duckdb/Cargo.toml -- -D warnings
export DOVETAIL_EXTENSION="$(scripts/build-extension.sh)"
cargo test -p dovetail-core --test duckdb_extension
```

[CI](.github/workflows/ci.yml) runs all of these on your pull request.

The files in [docs/](docs/) explain how each part works and why. Read the one for the part you are changing.

## Where dovetail stops and Apache Ossie starts

`dovetail model` writes its result as an [Apache Ossie](https://ossie.apache.org) model. Ossie is an open specification with its own community, and dovetail is one program that writes it. That decides where a change belongs:

| You want to change | Where it goes |
|---|---|
| What an Ossie model can say: its datasets, fields, relationships and metrics | The [Ossie project](https://github.com/apache/ossie). We do not add to the core format here |
| What dovetail works out and puts in a model: keys, types, joins, roles and their evidence | Here |
| What dovetail records that Ossie has no place for, such as a table's role or a join's grade | Here, in the `custom_extensions` entries whose `vendor_name` is `MERIDIAN`. Open an issue first, because other programs read these keys |

Three rules follow:

- **A model must validate against the Ossie schema.** We test against the copy in [`vendor/ossie/`](vendor/ossie/), taken from one Ossie commit. Do not edit that copy to make a test pass. Moving to a newer version of the specification starts as an issue.
- **We do not invent a format.** Something the specification cannot hold goes in its extension entries, not in a new kind of file.
- **What a person decided stays as they wrote it.** dovetail proposes a model and people edit it, so a change must not rewrite or drop their decisions.

[docs/ossie-model.md](docs/ossie-model.md) lists what dovetail writes, key by key, and names the Ossie version and commit.

## Before you open a pull request

- Keep it to one change, and say what it does and why.
- Read [REVIEW.md](REVIEW.md). It is the checklist we review against.
- Add a line under `[Unreleased]` in [CHANGELOG.md](CHANGELOG.md) if someone using dovetail would notice the change.
- Check the licence of each dependency you add. Permissive licences such as MIT, BSD and Apache-2.0 are fine. We do not accept GPL or AGPL dependencies. Name any other licence in the pull request so we can decide.

## Licence

There is nothing to sign. You keep the copyright in your work, and you offer it under this repository's [MIT licence](LICENSE).

Everyone taking part follows the [code of conduct](https://github.com/meridian-online/.github/blob/main/CODE_OF_CONDUCT.md).
