# @neargpu/cli

`ngpu` is the operator CLI for [nearGPU](https://github.com/gesposito/neargpu). nearGPU serves open-weights models over OpenAI-style and Anthropic-style HTTP endpoints, and keeps GPU memory at zero while idle.

Use `ngpu` to log in to a Control Plane and manage providers, models, deployments and API keys. It also joins a machine to a Gateway as a worker, and shows the fleet and usage.

## Install

```bash
npm install -g @neargpu/cli
ngpu --help
```

It runs on Node.js 20 or later, or on Bun.

`ngpu node join` runs the worker binary. Install it with `cargo install neargpu-node-agent`, or point `NODE_AGENT_BIN` at a build.

## Quick start

```bash
ngpu login --email you@example.com --password '...'   # Control Plane on http://127.0.0.1:3001 by default
ngpu models list
ngpu deployments list
ngpu fleet
```

The config file lives at `~/.config/neargpu/config.json` and is written with mode `0600`.

## Documentation

- [Local development](https://github.com/gesposito/neargpu/blob/main/docs/local-development.md)
- [API and environment reference](https://github.com/gesposito/neargpu/blob/main/docs/api-reference.md)

## License

Apache-2.0
