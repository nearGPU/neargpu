# Delta for provider-orchestration

## MODIFIED Requirements

### Requirement: Custom TLS Trust and Credentials for Local AWS Emulation
When configured against a localhost endpoint such as `https://127.0.0.1:9297` (`aws/aws-emulator`), the AWS SDK client builder SHALL trust the emulator's generated `ca.pem` certificate, load `emulator_credentials`, and enforce path-style S3 addressing with `WhenRequired` checksum calculation. For an endpoint whose host is neither `localhost` nor a loopback address, it SHALL use neither of the two files.

#### Scenario: Connecting Rust AWS SDK clients to aws/aws-emulator
- **WHEN** `build_ec2_client` or `build_s3_client` is initialized with `https://127.0.0.1:9297` and `.data/aws-emulator/9297/ca.pem` exists
- **THEN** TLS handshakes and SigV4-authenticated S3/EC2 requests SHALL succeed offline without system root store modification

#### Scenario: The emulator's files beside a client for another machine
- **WHEN** a client is built for an endpoint such as `https://localhost.example.com`, and `.data/aws-emulator/9297/ca.pem` exists
- **THEN** the client SHALL NOT trust a server because of that file, and SHALL NOT sign requests with the emulator's keys
