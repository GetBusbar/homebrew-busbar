# homebrew-busbar

Homebrew tap for [Busbar](https://getbusbar.com) — a single-binary LLM gateway.

```sh
brew tap GetBusbar/busbar
brew trust GetBusbar/busbar   # Homebrew 6+ requires trusting a third-party tap once
brew install busbar

busbar --version
```

> On Homebrew 6 and newer, a third-party tap must be trusted once before its formulae will load (`brew trust GetBusbar/busbar`). Older Homebrew versions skip this step.

The formula installs the prebuilt binary from [GitHub Releases](https://github.com/GetBusbar/busbar/releases) (macOS and Linux, Apple Silicon + Intel). To verify provenance independently:

```sh
brew fetch GetBusbar/busbar/busbar
gh attestation verify "$(brew --cache GetBusbar/busbar/busbar)" --repo GetBusbar/busbar
```

Attestations cover the downloaded release archive, not the extracted executable.
The commands above verify the version currently selected by the tap.

## busbar-admin

The tap also ships `busbar-admin`, the CLI for the gateway's admin API:

```sh
brew install busbar-admin
```

Prebuilt for macOS (Apple Silicon + Intel) and Linux x86_64; there is no Linux arm64 build.

## Upgrading

```sh
brew update && brew upgrade busbar
brew upgrade busbar-admin   # if installed
```

Formula updates are maintained on the private GitLab repository and mirrored here.
Version and checksum updates must refer to the approved release artifacts.

`set-shas` serializes cooperating release writers with a per-directory lock
(`.set-shas.lock`, created owner-only `0600`, so all release updates on a
checkout must run under the same user account) and checks the formula's
identity and contents before renaming the staged update.
For checksum-only updates and `--check-shas` verification of a versioned formula,
pass `--expected-version VERSION`. For updates, the tool compares it with the
formula's version under the directory lock. Use `--version VERSION` to advance
the formula to a new release and update its checksums together.

Pass the tag of the release that supplied the verified checksums as
`--release-tag vVERSION`. The tag must exactly match the target formula version
with a leading `v`. Updates and checksum verification require this flag if any
archive filename lacks the target version as a delimited token, as in the
gateway's `busbar-aarch64-apple-darwin.tar.gz`. Admin archives embed the version
in their filenames, so the flag is optional with `set-shas` and checked when supplied.

For release verification via `scripts/ci/check_formulae.sh`, supply all three
nonempty variables for each release being verified. Manifest paths must be
inside the checkout and `set-shas` must be on `PATH`.

| Formula | Manifest path | Expected formula version | Verified release tag |
| --- | --- | --- | --- |
| `busbar` | `BUSBAR_SHA256SUMS` | `BUSBAR_EXPECTED_VERSION` | `BUSBAR_RELEASE_TAG` |
| `busbar-admin` | `BUSBAR_ADMIN_SHA256SUMS` | `BUSBAR_ADMIN_EXPECTED_VERSION` | `BUSBAR_ADMIN_RELEASE_TAG` |

Manual editor saves require exclusive access to the checkout. Wait for all
`set-shas` runs to finish before saving and keep them stopped until the save
completes. POSIX `renameat` cannot atomically compare and replace the file, so an
uncooperating writer can still change it between the final check and the rename.

If a `set-shas` process is terminated abruptly (for example by `SIGKILL` or an
interrupt during an update):
- Before the final `renameat`, the existing formula remains intact and a
  temporary `.set-shas-*.tmp` file may remain in the formula directory.
- After `renameat` succeeds (before parent-directory sync completes), the
  updated formula is already visible on disk with unconfirmed durability.

Once no `set-shas` process is running against the checkout, remove any leftover
`.set-shas-*.tmp` files and verify the formula's version and checksums before
committing or retrying.
