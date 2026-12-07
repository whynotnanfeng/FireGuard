# Security Policy

## Reporting a vulnerability

Please **do not** open a public issue for security vulnerabilities.

Report privately with:

- affected component and version (or commit SHA)
- reproduction steps or a proof of concept
- impact assessment
- whether the issue is already public

You will receive an acknowledgement, and we will coordinate a fix and a disclosure timeline with you.

## Scope

The following are in scope:

- authentication, authorisation and session handling
- tenant / organisation data isolation
- media access control (RTSP / HLS / WebRTC / VOD)
- model upload, validation and sandboxing
- remote model service integration (credential handling, egress control, data exfiltration)
- SSRF, path traversal, injection, denial of service
- secret storage and rotation
- audit logging completeness and tamper resistance

## Known hardening items

The current codebase has known gaps that are being addressed as tracked tasks. If you find one of these, you may still report it, but it is likely already scheduled:

- media gateway binding and authentication
- open self-service registration
- unauthenticated endpoints (VOD playlist, WebRTC proxy, diagnostic log endpoints, heartbeat)
- cross-user notification topic
- long-lived tokens in query strings
- model file validation on upload
- SSRF on device discovery and stream source URLs
- third-party licence inventory and SBOM

## Supported versions

Only the latest release of each edition receives security fixes.

| Edition | Supported |
|---|---|
| Portable / Edge | latest |
| Platform / Center | latest |

## Deployment guidance

- Bind the media gateway to loopback and put it behind the application proxy.
- Disable self-service registration; use first-run administrator initialisation or invitation codes.
- Keep remote model services disabled unless required; when enabled, restrict egress with an allow-list and audit every call — remote inference means video and audio leave your network.
- Run the service with least privilege and restrict the data directory ACL.
- Enable TLS; consider national cryptographic algorithms where required by local regulation.
