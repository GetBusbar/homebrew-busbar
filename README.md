# Busbar for Homebrew

Use this tap to install [Busbar](https://github.com/GetBusbar/busbar) on macOS or Linux. **The tap currently pins Busbar 1.5.5.** The 1.6.0 commands below apply once the corresponding signed assets and formulae are published. Check availability with `brew search GetBusbar/busbar/`.

| Formula | What to choose |
| --- | --- |
| [`busbar`](Formula/busbar.rb) (`default`) | The all-in-one gateway with bundled plugins, about 40 MB. Recommended for 99% of users. |
| `busbar-lite` (`lite`) | The minimal engine, about 25 MB. Supply individual signed plugins in `plugins/`. |
| `busbar-migrate` | A standalone tool to migrate a 1.5.5 configuration to 1.6.0 or restore the original. |
| [`busbar-admin`](Formula/busbar-admin.rb) | Separately versioned [admin CLI](https://github.com/GetBusbar/busbar-cli-admin/releases) for info, keys, hooks and configuration. |

The default gateway and Lite support Apple Silicon and Intel Macs, plus arm64 and x86_64 Linux. Standalone `busbar-migrate` ships from its own tool release (`https://getbusbar.com/download/busbar-migrate/v<version>/`). The admin CLI supports both Mac architectures and x86_64 Linux.

## Install

```sh
brew tap GetBusbar/busbar
brew trust GetBusbar/busbar   # Homebrew 6 and newer only
brew install busbar
busbar --version
```

The default build includes the standard plugins. For the optional admin CLI, run `brew install busbar-admin`.

## Run Lite with individual plugins

From the working directory you will use to run the gateway, create the plugin directory and install Lite when available.

```sh
brew install busbar-lite
busbar-lite --version
mkdir -p plugins
```

Lite reports `busbar` on the first version line and `linked=0` on the distribution line. Download the signed plugin tarballs for your OS, architecture and engine version. Include the planes and transports your configuration uses. Place each `.tar.gz` in `plugins/` **without unpacking it**. Keep the directory outside Homebrew's Cellar.

Merge this block into `config.yaml`. A relative `dir` is resolved from the gateway's working directory. Use an absolute path if your service starts elsewhere.

```yaml
plugins:
  enabled: true
  dir: plugins
```

```sh
busbar-lite --list-plugins --config ./config.yaml
busbar-lite --validate --config ./config.yaml
busbar-lite --config ./config.yaml
```

Keep signature checks enabled. Restart after changing the plugin set. See the [Plugin Guide](https://github.com/GetBusbar/busbar/blob/main/docs/plugins.md) for trust settings and configuration.

## Upgrading from 1.5.5

Read the [upgrade guide](https://github.com/GetBusbar/busbar/blob/dev/docs/migration-1.6.md). Stop all 1.5.5 processes and back up the configuration directory and store. Once the packages are available, run the standalone tool against the actual configuration file before starting 1.6.0.

```sh
brew update
brew install busbar-migrate
busbar-migrate --version
busbar-migrate ./config.yaml
brew upgrade busbar
busbar --validate --config ./config.yaml
```

The migrator edits the file in place. Keep the recovery key and `config.yaml.1.5.5` together. To roll back the configuration, stop the gateway and run `busbar-migrate --restore ./config.yaml`. Follow the upgrade guide for store recovery and restarting the old gateway.

For routine updates, run `brew update` and upgrade only the formulae you installed.

```sh
brew upgrade busbar
brew upgrade busbar-lite
brew upgrade busbar-migrate
brew upgrade busbar-admin
```

## Verifying provenance

Homebrew checks the SHA-256 of the download for your OS and architecture. For 1.6.0 and later, follow [Verify it yourself](https://getbusbar.com/docs/deploy/binary/#verify-it-yourself) to authenticate the release key and verify the signed `SHA256SUMS` with cosign, including its timestamp. Compare the cached download against the entry for the **exact filename** in the formula. For the default Linux x86_64 archive, use the following commands after confirming the key fingerprint for this release.

```sh
formula=GetBusbar/busbar/busbar
asset=busbar-x86_64-unknown-linux-gnu.tar.gz
cosign verify-blob --key busbar.pub --trusted-root busbar-trusted-root.json \
  --use-signed-timestamps --insecure-ignore-tlog=true \
  --bundle SHA256SUMS.sigstore.json SHA256SUMS &&
brew fetch "$formula" &&
archive="$(brew --cache "$formula")" &&
actual="$(shasum -a 256 "$archive" | awk '{print $1}')" &&
[ "${#actual}" -eq 64 ] &&
awk -v name="$asset" -v sha="$actual" '
  $2 == name {count++; ok = ($1 == sha)}
  END {
    if (count == 1 && ok) { print "OK: " name; exit 0 }
    print "MISMATCH: " name > "/dev/stderr"; exit 1
  }
' SHA256SUMS
```

For GitHub release archives with a build attestation, including the currently pinned 1.5.5 release, you can also verify the archive using GitHub’s trust root.

```sh
brew fetch GetBusbar/busbar/busbar
gh attestation verify "$(brew --cache GetBusbar/busbar/busbar)" --repo GetBusbar/busbar
```

## Maintaining the formulae

The checked-in engine formula is `Formula/busbar.rb`. Lite and Migrate require version 1.6.0 or later. To stage a 1.6+ release, pass the stable tag, the cosign-verified manifest, the SHA-256 of that manifest from the verified owner-signed release handoff, and a new staging directory. Never derive the approval digest from an untrusted download.

```sh
ruby scripts/render-release.rb --migrate-sums "$MIGRATE_SUMS" --migrate-digest "$MIGRATE_APPROVED_DIGEST" \
  "$TAG" "$SUMS" "$APPROVED_DIGEST" "$STAGE"
```

By default the renderer requires all three packages. Append explicit package names, for example `busbar busbar-lite`, to stage only those packages. `busbar` requires all four `busbar-<target>.tar.gz` archives. `busbar-lite` requires all four canonical raw Lite binaries (`busbar-aarch64-apple-darwin-lite` and `busbar-x86_64-apple-darwin-lite` on macOS, plus `busbar-aarch64` and `busbar-x86_64` on Linux); the formula selects by OS and CPU and installs the file as `busbar-lite`. Standalone `busbar-migrate` requires `--migrate-sums` and `--migrate-digest` and uses `https://getbusbar.com/download/busbar-migrate/v<version>/busbar-migrate-<version>-<target>.tar.gz` verified against its own `SHA256SUMS` and `busbar-migrate-<version>.cdx.json` SBOM. A missing asset, missing SBOM, or unapproved manifest fails closed. Each engine archive or raw binary must have a distinct digest across all staged formulae. The versioned SBOM binds the unversioned filenames to the tag.

Promote the staged `.rb` files together to `Formula/`, keeping `busbar-admin.rb` separate. Run the release verification below before publishing. Each installed formula also checks its command's version with `brew test`.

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
  - Admin archives include the version in their filenames, so the flag is optional for direct `set-shas` invocations. The release verification script requires all three admin variables together.

### Release verification

To verify a release with `scripts/ci/check_formulae.sh`, set all three variables below to non-empty values for each release you verify. Manifest paths must be inside the checkout, and `set-shas` must be on `PATH`.

| Formula | Manifest path | Expected formula version | Verified release tag |
| --- | --- | --- | --- |
| `busbar` and `busbar-lite` when present | `BUSBAR_SHA256SUMS` | `BUSBAR_EXPECTED_VERSION` | `BUSBAR_RELEASE_TAG` |
| `busbar-migrate` (standalone tool release) | `BUSBAR_MIGRATE_SHA256SUMS` | `BUSBAR_MIGRATE_EXPECTED_VERSION` | `BUSBAR_MIGRATE_RELEASE_TAG` |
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

`set-shas` uses only the Rust standard library (minimum Rust 1.89) and requires `ruby` on `PATH` for checksum updates and verification:

```sh
cargo build --manifest-path tools/ci-checks/Cargo.toml
cargo test --manifest-path tools/ci-checks/Cargo.toml
```

To check the formulae with Homebrew (tap formulae keep an explicit `version` for `BASE` URL interpolation, so `--except version` skips Homebrew's redundant-version warning):

```sh
brew audit --strict --except version GetBusbar/busbar/busbar GetBusbar/busbar/busbar-admin
brew test GetBusbar/busbar/busbar
```

The formula proposed for Homebrew core is in [`core-submission/`](core-submission/README.md).

## Security

See [SECURITY.md](SECURITY.md) to report a vulnerability.

## License

Apache-2.0. See [LICENSE](LICENSE).
