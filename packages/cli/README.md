# @neargpu/cli

`ngpu` is the operator CLI for [nearGPU](https://github.com/nearGPU/neargpu). nearGPU serves open-weights models over OpenAI-style and Anthropic-style HTTP endpoints, and keeps GPU memory at zero while idle.

Use `ngpu` to log in to a Control Plane and manage providers, models, deployments and API keys. It also joins a machine to a Gateway as a worker, and shows the fleet and usage.

## Install

```bash
npm install -g @neargpu/cli
ngpu --help
```

It runs on Node.js 20 or later, or on Bun.

`ngpu node join` and uploads with `--file` run the worker binary, `neargpu-node-agent`, from your `PATH`. Install it with `cargo install neargpu-node-agent`, or point `NODE_AGENT_BIN` at a build. On Apple Silicon macOS, `brew install neargpu/tap/ngpu` installs prebuilt `ngpu`, `neargpu-node-agent`, and `neargpu-gateway` together.

Start `ngpu node join` in a folder of your own. The worker keeps its models in `.data/worker-cache` of the current folder, and trusts what it finds there.

## Quick start

```bash
ngpu login --email you@example.com --password '...'   # Control Plane on http://127.0.0.1:3001 by default
ngpu models list
ngpu deployments list
ngpu fleet
```

The config file lives at `~/.config/neargpu/config.json` and is written with mode `0600`. It holds the addresses of the Control Plane and the Gateway, your login and the cluster token. `ngpu` sends the login only to that Control Plane, and the token only to that Gateway. If you work with several installations, keep one file for each, with `--config <path>` or `NGPU_CONFIG_PATH`.

A login ends after seven days without use. `ngpu` then asks you to run `ngpu login` again.

## Commands

- `ngpu login` — Authenticate with email/password (`--sign-up`) or browser device code (`--device`)
- `ngpu providers list | add` — Register standby Macs (`remote-node`, `node://`, `gang://`) and cloud GPU providers (`runpod`, `aws-ec2`, `akash`, `openstack`, `prime-intellect`)
- `ngpu models list | push | update | delete` — Shard `.gguf` / `.safetensors` files or MLX directories into S3/R2 and configure engines (`llama-server`, `splash`, `mlx`, `mistral-rs`), speculative decoding, and `--extra-arg` flags
- `ngpu adapters list | push | delete` — Manage S3/R2-backed `.gguf` LoRA adapters
- `ngpu deployments list | create | delete` — Bind models to primary and fallback GPU providers and instance types with scale-to-zero idle timeouts
- `ngpu adapt quantize | finetune | jobs | gate` — Run `imatrix` quantization or fine-tuning jobs and gate promotion on `@neargpu/bench` scorecards
- `ngpu keys list | create | revoke` — Issue model-scoped and provider-pinned `ngpu_sk_...` API keys
- `ngpu node join` — Join a standby GPU machine or Thunderbolt `gang://` rank outbound over WebSocket
- `ngpu fleet` & `ngpu usage` — Inspect warm workers, standby nodes and rented machines, see why a start has failed, and compare cached prompt tokens, TTFT, and `tok/s` by model, provider, or engine
- `ngpu config` — Show the configuration file, the addresses in use, and whether there is a login

## Documentation

- [Progressive developer guide](https://github.com/nearGPU/neargpu/blob/main/docs/developer-guide.md)
- [Local development](https://github.com/nearGPU/neargpu/blob/main/docs/local-development.md)
- [Cloud deployment & provider guides](https://github.com/nearGPU/neargpu/blob/main/docs/cloud-deployment.md)
- [Coding harness integration](https://github.com/nearGPU/neargpu/blob/main/docs/harnesses.md)
- [Agentic & SWE-bench evaluation](https://github.com/nearGPU/neargpu/blob/main/docs/benchmarks.md)
- [API and environment reference](https://github.com/nearGPU/neargpu/blob/main/docs/api-reference.md)

## License

Apache-2.0
