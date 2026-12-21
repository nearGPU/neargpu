# Spec Delta

## ADDED Requirements

### Requirement: CLI Provider-Pinned Key Issuance and Inspection
The `ngpu` CLI SHALL accept an optional `--provider <providerId>` flag on `ngpu keys create` to pin issued harness API keys to a target compute provider, and SHALL display any pinned provider binding in `ngpu keys list` output.

#### Scenario: Issuing and listing a provider-pinned harness API key from the CLI
- **WHEN** an authenticated operator runs `ngpu keys create --name opencode-mac --models qwen-coder --provider mac-studio` followed by `ngpu keys list`
- **THEN** the CLI SHALL pass `providerId: "mac-studio"` to `POST /api/v1/keys` and display the `mac-studio` provider binding in `ngpu keys list`
