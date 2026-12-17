# homebrew-busbar

Homebrew tap for [Busbar](https://github.com/GetBusbar/busbar), the single-binary LLM gateway. It installs the prebuilt `busbar` gateway binary and the `busbar-admin` admin CLI on macOS and Linux.

| | |
| --- | --- |
| **Kind** | Homebrew tap (public distribution tool) |
| **Formulae** | `busbar`, `busbar-admin` |
| **Busbar** | 1.5.5 (1.6.0 on release) |
| **License** | Apache-2.0 |
| **Links** | [Busbar](https://github.com/GetBusbar/busbar) · [Plugin Guide](https://github.com/GetBusbar/busbar/blob/main/docs/plugins.md) · [Security](SECURITY.md) |

## Install

```sh
brew tap GetBusbar/busbar
brew trust GetBusbar/busbar   # Homebrew 6+ requires trusting a third-party tap once
brew install busbar

busbar --version
```

> On Homebrew 6 and newer, you must trust a third-party tap once before its formulae will load (`brew trust GetBusbar/busbar`). Older Homebrew versions skip this step.

## Formulae

| Formula | Installs | Source | Platforms |
| --- | --- | --- | --- |
| [`busbar`](Formula/busbar.rb) | `busbar` gateway binary | [GetBusbar/busbar releases](https://github.com/GetBusbar/busbar/releases) | macOS (Apple Silicon, Intel), Linux (arm64, x86_64) |
| [`busbar-admin`](Formula/busbar-admin.rb) | `busbar-admin` CLI for the gateway admin API (info, keys, hooks, config) | [GetBusbar/busbar-cli-admin releases](https://github.com/GetBusbar/busbar-cli-admin/releases) | macOS (Apple Silicon, Intel), Linux x86_64 |

Both formulae install prebuilt release archives. Each archive is pinned by SHA-256 to its OS and architecture block in the formula. `brew test` checks that the installed binary reports the formula's version.

The `busbar` formula installs the default Busbar distribution. Signed drop-in plugins that are not linked into the default binary are distributed and loaded separately. See the [Plugin Guide](https://github.com/GetBusbar/busbar/blob/main/docs/plugins.md).

### busbar-admin

```sh
brew install busbar-admin
```

There is no Linux arm64 build of `busbar-admin`.

## Verifying provenance

For Busbar 1.6.0+ releases, you can verify a release archive with GitHub's build attestation (using GitHub's trust root rather than files on the release page), or download `SHA256SUMS`, `SHA256SUMS.sigstore.json`, and `busbar.pub` from the release page, compare `busbar.pub`'s SHA-256 fingerprint against the key fingerprint published on `getbusbar.com`, verify the signed `SHA256SUMS` bundle with `cosign`, and compare Homebrew's cached archive against the matching entry in `SHA256SUMS`:

```sh
# Option 1: GitHub build attestation
brew fetch GetBusbar/busbar/busbar
gh attestation verify "$(brew --cache GetBusbar/busbar/busbar)" --repo GetBusbar/busbar

# Option 2: cosign verification (after confirming busbar.pub's SHA-256 fingerprint on getbusbar.com)
brew fetch GetBusbar/busbar/busbar &&
cosign verify-blob --key busbar.pub --bundle SHA256SUMS.sigstore.json SHA256SUMS &&
archive="$(brew --cache GetBusbar/busbar/busbar)" &&
actual="$(shasum -a 256 "$archive" | awk '{print $1}')" &&
[ "${#actual}" -eq 64 ] && grep -E "^$actual " SHA256SUMS
```

For the 1.5.5 release currently pinned in the tap, you can verify its GitHub build attestation:

```sh
brew fetch GetBusbar/busbar/busbar
gh attestation verify "$(brew --cache GetBusbar/busbar/busbar)" --repo GetBusbar/busbar
```

Checks cover the downloaded release archive, not the extracted executable. These commands verify the version that the tap currently selects.

## Upgrading

```sh
brew update && brew upgrade busbar
# if busbar-admin is installed:
brew upgrade busbar-admin
```

### From Busbar 1.5.5

Once Busbar 1.6.0 is published to the tap (currently serving 1.5.5), update the tap and upgrade the `busbar` formula as shown above. Before restarting the gateway on 1.6.0, read the 1.6.0 upgrade notes in the [Busbar repository](https://github.com/GetBusbar/busbar).

## Maintaining the formulae

Version and checksum updates must refer to approved release artifacts. They are applied with `set-shas`, a std-only Rust tool in [`tools/ci-checks`](tools/ci-checks/Cargo.toml):

```sh
cargo run --manifest-path tools/ci-checks/Cargo.toml -- --help
```

```text
set-shas FORMULA --checksums FILE [--version VERSION | --expected-version VERSION] [--release-tag TAG]
set-shas FORMULA ASSET=SHA256 [ASSET=SHA256 ...] [--version VERSION | --expected-version VERSION] [--release-tag TAG]
set-shas FORMULA --check-shas [--expected-version VERSION] [--release-tag TAG] (--checksums FILE | ASSET=SHA256 ...)
set-shas FORMULA --check-version VERSION
```

- **Checksum binding:** each checksum must be bound to the exact archive filename used by a `url` declaration in the formula, through a `SHA256SUMS` manifest or `ASSET=SHA256` pairs.
  - With explicit pairs, every pair must match a formula archive, and every formula archive must be covered.
  - With a manifest, every formula archive must be present, and unrelated release assets are ignored.
  - Bare positional SHA-256 values are rejected so that architectures can't be swapped silently.
  - `--check-shas` (alias `--verify`) compares the formula against the supplied checksums without writing.
- **Versions:** versions must be stable `MAJOR.MINOR.PATCH`.
  - Checksum-only updates and `--check-shas` on a versioned formula require `--expected-version VERSION`.
  - For updates, `set-shas` compares the expected version with the formula's version under the directory lock.
  - Use `--version VERSION` to move the formula to a new release and update its checksums in the same run.
- **Release tag:** pass the tag of the release that supplied the verified checksums as `--release-tag vVERSION`. It must exactly match the target formula version with a leading `v`.
  - Updates and checksum verification require this flag if any archive filename lacks the target version as a delimited token. The gateway's `busbar-aarch64-apple-darwin.tar.gz` is one example.
  - Admin archives include the version in their filenames, so the flag is optional for them and is checked when supplied.

### Release verification

To verify a release with `scripts/ci/check_formulae.sh`, set all three variables below to non-empty values for each release you verify. Manifest paths must be inside the checkout, and `set-shas` must be on `PATH`.

| Formula | Manifest path | Expected formula version | Verified release tag |
| --- | --- | --- | --- |
| `busbar` | `BUSBAR_SHA256SUMS` | `BUSBAR_EXPECTED_VERSION` | `BUSBAR_RELEASE_TAG` |
| `busbar-admin` | `BUSBAR_ADMIN_SHA256SUMS` | `BUSBAR_ADMIN_EXPECTED_VERSION` | `BUSBAR_ADMIN_RELEASE_TAG` |

### Concurrency and crash recovery

`set-shas` uses a per-directory lock to serialize cooperating release writers. The lock file is `.set-shas.lock`, created owner-only (`0600`), so every release update on a checkout must run under the same user account. Before it renames the staged update into place, `set-shas` checks that the formula's identity and contents haven't changed.

Manual editor saves need exclusive access to the checkout:

- Wait for all `set-shas` runs to finish before you save.
- Don't start new runs until the save completes.

POSIX `renameat` can't compare and replace a file atomically, so a writer that doesn't use the lock can still change the formula between the final check and the rename.

If a `set-shas` process stops abruptly, for example from `SIGKILL` or an interrupt during an update:

- **Before the final `renameat`:** the existing formula is intact. A temporary `.set-shas-*.tmp` file may remain in the formula directory.
- **After `renameat` succeeds but before the parent directory sync completes:** the updated formula is already visible on disk, but its durability isn't confirmed.

Once no `set-shas` process is running against the checkout, remove any leftover `.set-shas-*.tmp` files. Then verify the formula's version and checksums before you commit or retry.

## Building & Testing

`set-shas` uses only the Rust standard library (minimum Rust 1.89):

```sh
cargo build --manifest-path tools/ci-checks/Cargo.toml
cargo test --manifest-path tools/ci-checks/Cargo.toml
```

To check the formulae with Homebrew:

```sh
brew audit --strict GetBusbar/busbar/busbar GetBusbar/busbar/busbar-admin
brew test GetBusbar/busbar/busbar
```

The formula proposed for Homebrew core is in [`core-submission/`](core-submission/README.md).

## License

Apache-2.0. See [LICENSE](LICENSE).
