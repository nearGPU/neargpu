# Releasing to crates.io and npm

Four Rust crates and one npm package are published. Everything else stays in the repository.

| Package               | Registry  | What it is                                                          |
| :-------------------- | :-------- | :------------------------------------------------------------------ |
| `neargpu-protocol`    | crates.io | Library: wire types shared by the other crates                      |
| `neargpu-provisioner` | crates.io | Library: compute provider drivers                                   |
| `neargpu-gateway`     | crates.io | Binary: `neargpu-gateway`                                           |
| `neargpu-node-agent`  | crates.io | Binary: `neargpu-node-agent`, which `ngpu node join` runs from PATH |
| `@neargpu/cli`        | npm       | Binary: `ngpu`, bundled to one JavaScript file for Node 20+ or Bun  |

`neargpu-local-reconciler` (`publish = false`) and the `private` workspaces (`@neargpu/bench`, `@neargpu/db`, `@neargpu/control-plane`) are not published. The Control Plane still runs from a checkout.

<!-- prettier-ignore -->
> [!CAUTION]
> A crates.io version is permanent: it can be yanked but never deleted or replaced. npm allows `npm unpublish` only within 72 hours. Run the dry runs below before every release.

## One-time setup

- **crates.io:** sign in with GitHub, create an API token with the `publish-new` and `publish-update` scopes, and run `cargo login`. After the first publish, add co-owners with `cargo owner --add`.
- **npm:** the `@neargpu` scope needs an npm organization (or user) named `neargpu`. Create it on npmjs.com, turn on two-factor authentication, and run `npm login`.

## Release steps

1. **Pick the version** and set it in three places:
   - `version` under `[workspace.package]` in `Cargo.toml`
   - the `=X.Y.Z` pins on `neargpu-protocol` and `neargpu-provisioner` under `[workspace.dependencies]` in `Cargo.toml`
   - `version` in `packages/cli/package.json`

   Then run `cargo check --workspace` so `Cargo.lock` picks up the new version, and commit the change.

2. **Run the gate:** `bun run check`.

3. **Dry-run both registries** from a clean tree:

   ```bash
   sfw cargo package --workspace --exclude neargpu-local-reconciler --locked
   (cd packages/cli && bun pm pack --dry-run)
   ```

   `cargo package` builds each crate from its packaged sources, the way crates.io will see them. `bun pm pack` runs the `prepack` build and lists the files that go in the tarball: `package.json`, `LICENSE`, `README.md` and `dist/ngpu.js`.

4. **Publish the crates.** Cargo publishes them in dependency order (protocol, provisioner, then the two binaries):

   ```bash
   sfw cargo publish --workspace --exclude neargpu-local-reconciler --locked
   ```

   If `sfw` reports a certificate error for `index.crates.io`, use the `CARGO_HTTP_CAINFO` form from `AGENTS.md`.

5. **Publish the CLI.** `prepack` rebuilds `dist/ngpu.js` and copies the root `LICENSE` first:

   ```bash
   cd packages/cli && npm publish
   ```

6. **Tag the release:** `git tag vX.Y.Z && git push origin vX.Y.Z`.

## Checking a release

```bash
cargo install neargpu-gateway neargpu-node-agent
npm install -g @neargpu/cli
ngpu --help
command -v neargpu-gateway neargpu-node-agent
```

The node agent still needs `llama-server` (or the engine a model names) on PATH, as it does in a checkout.
