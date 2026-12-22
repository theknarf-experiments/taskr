# Releasing taskr

Releases are built by [dist](https://opensource.axo.dev/cargo-dist/) (pinned in `mise.toml`,
configured in `dist-workspace.toml`) and published as GitHub Releases. crates.io is not an
option yet: taskr depends on git crates (dep2, the Subduction fork) and `[patch.crates-io]`.

## Cutting a release

1. Bump `version` in the root `Cargo.toml` (`[workspace.package]`), commit.
2. Tag and push: `git tag v0.2.0 && git push origin v0.2.0`.
3. `.github/workflows/release.yml` builds on each target's own runner (macOS 14 arm64,
   Ubuntu 22.04 x86_64 and arm64; clingo's C++ build isn't cross-compiled), then creates the
   GitHub Release with the archives, their checksums and `taskr-cli-installer.sh`.

A tag with a pre-release suffix (`v0.2.0-rc.1`) makes a pre-release. Pull requests run only
`dist plan`, as a check that the config still works.

Check locally before tagging:

```sh
dist plan                                                  # what a release would contain
dist build --artifacts=local --target x86_64-unknown-linux-gnu
```

After changing `dist-workspace.toml` (or upgrading dist in `mise.toml`), run `dist generate` to
regenerate the workflow; CI fails if the workflow and the config disagree.

## Installing a release

```sh
# Shell installer (macOS arm64, Linux x86_64/arm64), into ~/.cargo/bin
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/theknarf-experiments/taskr/releases/latest/download/taskr-cli-installer.sh | sh

# mise
mise use -g github:theknarf-experiments/taskr

# cargo-binstall (reads the manifest from git, since taskr isn't on crates.io)
cargo binstall --git https://github.com/theknarf-experiments/taskr taskr-cli
```

The repository is private for now, so these only work once it is public (or with a token for
mise and binstall).

## macOS signing

The macOS binary is ad-hoc signed (the linker does that, and Apple Silicon requires it), not
signed with a Developer ID or notarized. That's fine for the installs above: curl, mise and
binstall don't set the quarantine attribute Gatekeeper checks. A binary downloaded through a
browser from the Releases page *is* quarantined and macOS will refuse to open it
(`xattr -d com.apple.quarantine taskr` works around it). Signing and notarizing in CI (Apple
Developer Program) is only needed once people are told to download it that way.
