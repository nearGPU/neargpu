# Spec Delta

## ADDED Requirements

### Requirement: Opt-In Splash Engine Backend and Optional Soft Weight Release
The worker node agent SHALL support `engine: "splash"` (`SPLASH_BIN`), launching `splash serve` on `127.0.0.1` with `--model`, `--served-model-name`, `--max-context`, a `0700` persistent cache directory (`--persistent-cache`), `--decode-gap 5000`, `--strict-thinking auto`, synced `--draft-model`, and `extra_args`, and SHALL call `POST /v1/memory/release` on `StopEngine` when `SPLASH_SOFT_RELEASE=1`.

#### Scenario: Booting splash serve with persistent cache, draft weights, and supervised agent flags
- **WHEN** `neargpu-node-agent` starts an `engine: "splash"` bootstrap payload with `contextLength: 65536`, a synced draft model, and `extraArgs`
- **THEN** it SHALL ensure a `0700` persistent cache directory exists, spawn `splash serve` with `--persistent-cache`, `--decode-gap 5000`, `--strict-thinking auto`, `--max-context 65536`, and `--draft-model <draft_path>`, and wait for `/health` `200 OK`

### Requirement: Graceful SIGTERM Engine Drain, Per-Chunk Idle Timeout, and Tunnel Stream Cancellation
When stopping a local child engine on `StopEngine` or worker shutdown, `neargpu-node-agent` SHALL send `SIGTERM` first and wait up to `ENGINE_STOP_GRACE_SEC` before sending `SIGKILL` so disk-backed prompt caches flush cleanly; for tunnelled HTTP requests, it SHALL apply a per-chunk stream silence timeout rather than a 300-second total stream cap and SHALL abort the in-flight local engine HTTP request immediately upon receiving `CancelHttpRequest`.

#### Scenario: Graceful SIGTERM allows engine prompt cache flush before exit
- **WHEN** `StopEngine` is received for a running child engine that traps `SIGTERM` to flush state and exits within `ENGINE_STOP_GRACE_SEC`
- **THEN** `neargpu-node-agent` SHALL deliver `SIGTERM`, observe the clean exit without sending `SIGKILL`, and reply `EngineStopped`

#### Scenario: Aborting an upstream engine stream on CancelHttpRequest
- **WHEN** `neargpu-node-agent` is streaming `/v1/chat/completions` from its local engine and receives `CancelHttpRequest { stream_id }` from the gateway
- **THEN** it SHALL abort the in-flight local HTTP stream task immediately so the local engine closes generation on that slot
