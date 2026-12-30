# Releasing to crates.io, npm, and Homebrew

Five Rust crates, two npm CLI packages, and an Apple Silicon Homebrew tap formula are published. Everything else stays in the repository.

| Package               | Registry               | What it is                                                                                  |
| :-------------------- | :--------------------- | :------------------------------------------------------------------------------------------ |
| `neargpu-protocol`    | crates.io              | Library: wire types shared by the other crates                                              |
| `neargpu-provisioner` | crates.io              | Library: compute provider drivers                                                           |
| `neargpu`             | crates.io              | Library: umbrella SDK crate re-exporting `neargpu-protocol` and `neargpu-provisioner`       |
| `neargpu-gateway`     | crates.io              | Binary: `neargpu-gateway`                                                                   |
| `neargpu-node-agent`  | crates.io              | Binary: `neargpu-node-agent`, which `ngpu node join` runs from PATH                         |
| `neargpu`             | npm                    | Binary: `ngpu` (and `neargpu`) CLI for Node 20+ or Bun (`npx neargpu` / `npm i -g neargpu`) |
| `@neargpu/cli`        | npm                    | Binary: `ngpu` under the `@neargpu` npm scope                                               |
| `neargpu/tap/ngpu`    | `nearGPU/homebrew-tap` | Prebuilt macOS `arm64` archive bundling `ngpu`, `neargpu-node-agent`, and `neargpu-gateway` |

`neargpu-local-reconciler` (`publish = false`) and the `private` workspaces (`@neargpu/bench`, `@neargpu/db`, `@neargpu/control-plane`) are not published. The Control Plane still runs from a checkout.

The workflow [`release.yml`](../.github/workflows/release.yml) builds, tests and publishes a version on GitHub's machines. Left to a person are the approvals, one on GitHub and one on npm, and the Homebrew formula. No crates.io or npm token is needed, because both registries trust the workflow itself ([trusted publishing](https://crates.io/docs/trusted-publishing)).

<!-- prettier-ignore -->
> [!CAUTION]
> A crates.io version is permanent: it can be yanked but never deleted or replaced. npm allows `npm unpublish` only within 72 hours. Do the dry run of step 4 before every release.

## Release a version

The registries have to know the workflow first: see [Set up once](#set-up-once). You need write access to this repository and to `nearGPU/homebrew-tap`, a place among the reviewers of the `release` environment, and an npm account that may publish both packages.

1. **Pick the version** and set it in four places:
   - `version` under `[workspace.package]` in `Cargo.toml`
   - the `=X.Y.Z` pins on `neargpu-protocol` and `neargpu-provisioner` under `[workspace.dependencies]` in `Cargo.toml`
   - `version` in `packages/cli/package.json` and `packages/neargpu/package.json`

   Then run `cargo check --workspace` and `sfw bun install` so `Cargo.lock` and `bun.lock` pick up the new version.

2. **Write the release notes** in `docs/releases/vX.Y.Z.md`. They become the text of the GitHub release. Begin with what people have to do before they update; [v0.2.0](./releases/v0.2.0.md) is an example.

3. **Run the gate,** `bun run check`. Then commit, and push to `main`.

4. **Do a dry run.** It builds and tests everything and publishes nothing:

   ```bash
   gh workflow run release.yml -f version=X.Y.Z
   ```

   Follow it in the repository's Actions tab. When it has passed, the run's page offers the npm packages and the macOS archive for download, in case you want to try them.

5. **Start the release:**

   ```bash
   gh workflow run release.yml -f version=X.Y.Z -f dry_run=false
   ```

   The run builds and tests everything again, then waits. Open its page, click **Review deployments**, select `release`, and click **Approve and deploy**. This publishes the crates, hands both packages to npm, and then creates the tag `vX.Y.Z` and the GitHub release. Don't push the tag yourself: the workflow refuses a version that has one.

6. **Approve both packages on npm.** Until then nobody can install them. Sign in to npmjs.com, open **Staged Packages** in your account settings, and approve `@neargpu/cli` and `neargpu`. npm asks for your second factor.

7. **Update the formula.** The summary on the run's page shows the new `version`, `url` and `sha256` for `Formula/ngpu.rb` in `nearGPU/homebrew-tap`. Put them in, commit, and push to `main`.

8. [Check the release](#checking-a-release).

## If a run fails

- **Before the approval,** nothing is published. Fix the cause on `main`, and begin again with the dry run.
- **After the approval,** click **Re-run failed jobs** on the run's page, and approve again. Only the failed jobs run again, and crates that crates.io already has are left out. If the cause is in the code, release the next version instead, because the crates that are out can't be replaced.
- **crates.io or npm refuses the workflow:** compare the trusted publisher of that crate or package with the values under [Set up once](#set-up-once). On npm it may also have expired.

## Set up once

Do this in the given order, once `release.yml` is on `main`.

1. **GitHub:** in the repository's settings, under Environments, create the environment `release`. Turn on **Required reviewers** and add the people who may publish. With two or more of them, also turn on **Prevent self-review**, so that nobody can release alone. Allow deployments from `main` only, and don't allow administrators to bypass the rules. This has to come first: GitHub creates a missing environment when the workflow runs, without any of these rules.

2. **crates.io:** in the settings of each of the five crates, under Trusted Publishing, add GitHub with these values:

   | Field             | Value         |
   | :---------------- | :------------ |
   | Repository owner  | `nearGPU`     |
   | Repository name   | `neargpu`     |
   | Workflow filename | `release.yml` |
   | Environment       | `release`     |

3. **npm:** do this on the day of the release, because npm drops a trusted publisher that hasn't published within two days. It needs npm 11.15 or later and asks for your second factor:

   ```bash
   npm trust github @neargpu/cli --repo nearGPU/neargpu --file release.yml --env release --allow-stage-publish
   npm trust github neargpu --repo nearGPU/neargpu --file release.yml --env release --allow-stage-publish
   ```

   To replace one that has expired, look up its ID with `npm trust list <package>` and remove it with `npm trust revoke --id <id> <package>`.

4. **After the first release that worked,** close the old way in. On crates.io, turn on **Require trusted publishing for all new versions** for each crate and revoke the API tokens that could publish them. On npm, set the publishing access of both packages to **Require two-factor authentication and disallow tokens**.

A new crate or npm package can't start this way, because a registry only trusts a workflow for a package that exists. Publish its first version by hand, then set it up as above. A new npm package also has to be added to the workflow.

If GitHub Actions is down and a release can't wait, turn the settings of step 4 off and use the commands in the [guide of v0.2.0](https://github.com/nearGPU/neargpu/blob/v0.2.0/docs/releasing.md#release-steps), which published by hand.

## Checking a release

```bash
cargo install neargpu-gateway neargpu-node-agent
npm install -g neargpu   # or @neargpu/cli
brew install neargpu/tap/ngpu
ngpu --help
command -v neargpu-gateway neargpu-node-agent
```

Always give people the formula's own name, `neargpu/tap/ngpu`. The tap has the alias `neargpu` too, but Homebrew 6 and later refuses an alias until its formula is trusted, so `brew install neargpu/tap/neargpu` fails on a Mac that never had nearGPU.

The macOS archive comes with proof of which workflow and commit it was built from:

```bash
gh release download vX.Y.Z --repo nearGPU/neargpu
gh attestation verify neargpu-vX.Y.Z-aarch64-apple-darwin.tar.gz --repo nearGPU/neargpu
```

The node agent still needs `llama-server` (or the engine a model names) on PATH, as it does in a checkout.
