# RepoTunnel Release and Auto-Update Guide

RepoTunnel currently publishes **Linux x64 only** through GitHub Releases: Debian (`.deb`), RPM (`.rpm`), and AppImage packages with signed updater metadata. Windows and macOS installers/updater archives have been withdrawn pending native acceptance testing; their source code and separate validation checks remain.

The in-app updater is deliberately separate from RepoTunnel's MCP, Direct HTTPS, OAuth, AI Workspace and project data. Installing a newer application package must not replace the RepoTunnel application-data directory.

## Versioning

Use semantic versioning for future releases:

- Use a patch version for bug fixes and small safe improvements.
- Use a minor version for meaningful feature releases.
- Reserve `1.0.0` for the stable product milestone.

Find the current published version at [GitHub Releases](https://github.com/Yashwanth034/RepoTunnel/releases/latest). Version changes require a separate, explicitly authorized release; this guide intentionally does not pin a version.

Keep the version identical in `package.json`, `package-lock.json`, `src-tauri/Cargo.toml`, `src-tauri/Cargo.lock` and `src-tauri/tauri.conf.json`. The release workflow rejects mismatches.

## Validate before release

Run:

```bash
./scripts/check-release.sh
cargo fmt --manifest-path src-tauri/Cargo.toml -- --check
npm run check
npm run test:frontend
npm run build
cargo test --manifest-path src-tauri/Cargo.toml --lib
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
```

Also run the applicable live checks from `docs/acceptance.md`. Never publish a release only because compilation succeeded.

## Update signing key

RepoTunnel's updater uses Tauri's mandatory minisign verification. The public key is compiled into `src-tauri/tauri.conf.json`; the private key must never be committed.

The GitHub Actions repository secret required by the release workflow is:

```text
TAURI_SIGNING_PRIVATE_KEY
```

RepoTunnel's updater private key is password protected, so also configure:

```text
TAURI_SIGNING_PRIVATE_KEY_PASSWORD
```

Both secrets are required by the release workflow; it fails before building release packages when either is missing.

The release workflow must fail if the signing key is missing. Never fall back to an unsigned updater artifact.

Treat the updater private key as a long-term release identity. Losing it prevents existing installations from trusting future updates. If key rotation is ever required, ship a trusted transition release before retiring the old key.

## GitHub release pipeline

`.github/workflows/platform-build.yml` performs the release pipeline:

1. Run an authorized **`workflow_dispatch` rehearsal** on the intended release branch. Manual dispatch can test signed packaging but **cannot publish** a release.
2. Run Quality/security and Linux signed-package jobs. Separate Windows/macOS source validation remains available, but their installer jobs are disabled pending native acceptance. Rust sandbox tests run serially; the Ubuntu Quality runner uses restricted Bubblewrap/AppArmor support and fails closed if unavailable.
3. Review the release candidate and CI evidence; merge the approved PR into `main` without overwriting existing tags.
4. Create the exact, new, immutable `v<version>` tag on the **verified merge commit**. The tag-triggered workflow repeats all required quality and package checks before publication.
5. After the Linux and Quality/security prerequisite jobs succeed, collect only Linux packages and their signatures, generate a Linux-only `latest.json` and `RepoTunnel-SHA256SUMS.txt`, and publish the GitHub Release.
6. Verify the public release's version,  checksums, updater artifact URLs and signatures against what was uploaded.

**Protected tags:** Manual dispatch cannot publish or move tags. Never force-move, delete or reuse an existing release tag.

The installed application checks only the official endpoint:

```text
https://github.com/Yashwanth034/RepoTunnel/releases/latest/download/latest.json
```

The updater verifies the artifact signature with the public key embedded in RepoTunnel before installation.

## Platform coverage

RepoTunnel contains cross-platform updater code, but **only Linux x64 artifacts are currently distributed**:

- Linux x64: Debian, RPM and AppImage, each with updater signatures.
- Windows x64: native source checks remain available; NSIS/MSI installers are withheld pending native installation acceptance.
- macOS Apple Silicon and Intel: native source checks remain available; DMGs and signed `.app.tar.gz` updater archives are withheld pending native installation acceptance.

Linux development can validate the shared updater logic and release metadata, but installation/runtime behavior must be checked on the applicable native OS. CI packaging and tests do not replace installed-app acceptance checks. Exercise **Check for updates -> Update & Restart -> persisted-state health check** only on operating systems where RepoTunnel permits in-app installation. **macOS currently supports update discovery but blocks in-app installation** pending verified recovery; test DMG installation separately.

### macOS install safety gate

macOS source validation is available, but public macOS release artifacts are withheld. The current RepoTunnel safety policy also intentionally blocks in-app installation on macOS because a failed application replacement must not be allowed to remove the working installed `.app`.

Do not expose **Update & Restart** on macOS until RepoTunnel's current updater stack has a verified restore-on-failure path (either through an upstream fix or an independently validated RepoTunnel recovery implementation). Before removing the gate, run native macOS failure-injection testing as well as the normal patch-update acceptance test.

## Auto-update behavior

RepoTunnel checks for updates on startup and at a bounded interval while the desktop app is running. Settings also provides a manual **Check for updates** action.

When a newer version is available the user can review release notes, select **Later** (deferring reminders for 24 hours), or change automatic-check preferences. **Update & Restart** is offered only on platforms where RepoTunnel permits in-app installation; it is intentionally not available on macOS.

RepoTunnel refuses to begin installation while work that would be interrupted is active, including Home generation, Model Trial, managed processes, running terminal commands, active Team Mode tasks, Browser Automation or AI Workspace sessions.

Before installation RepoTunnel records the intended version transition. After restart it confirms that the expected version started and that core persisted state is still readable. A failed download, signature verification or install leaves the current application installed and records the failure instead of pretending the update succeeded.

## Data-preservation contract

Application updates do not replace or reset RepoTunnel's application-data directory. This preserves, subject to explicit future schema migrations:

- approved projects/workspaces and permissions;
- Project Memory / continuity state;
- MCP and OAuth state;
- Direct HTTPS and public-tunnel configuration;
- AI Workspace and desktop integration settings;
- History, checkpoints and operational records;
- Model Hub and local-model configuration;
- user preferences.

Any future data-schema migration must be backward-aware, tested independently, and included in the post-update health checks. Never combine an irreversible data migration with an updater change without a recovery plan.

## Release checklist

1. Confirm no credentials, signing keys, or other secrets are present in public source or release assets; release-only credentials remain in the CI secret store.
2. Verify the updater signing configuration is available to the release workflow.
3. For a separately **approved future release**, synchronize version files and update `CHANGELOG.md`.
4. Run validation and the applicable live acceptance checks. Confirm the intended Git publication and tag-protection operations have been authorized.
5. Run an authorized `workflow_dispatch` rehearsal on the release branch; it cannot publish. Validate quality and Linux signed-package jobs; validate Windows/macOS source separately before re-enabling installers.
6. Merge the verified release PR, create the new matching immutable version tag on the merge commit, and verify that the tag-triggered workflow passes before publication.
7. Verify updater manifests, signatures, checksums, and asset lists. Exclude package-inspection leftovers.
8. Test clean Linux packages on Linux; do not restore Windows/macOS distribution until each has passed separate native installation and security acceptance.
9. Exercise in-app installation only where enabled; preserve the current macOS install safety gate.
10. Confirm RepoTunnel restarts with its projects, security settings, Direct HTTPS, and continuity data intact.
