# Wayfinder #155 — Hacienda-owned client egress policy

This policy is enforced by the HTTP clients compiled into `hacienda-secrecy-client`.
It is not an OS firewall and does not constrain Claude/Codex or other processes launched
outside Hacienda.

## Allowed outbound operations

| Operation | Destination | Method and payload |
|---|---|---|
| LocalFull provider request | The configured Hacienda loopback gateway only (`localhost`, `127.0.0.1`, or `::1`, HTTP); the full configured URL must match | POST only, through `GatewayProviderTransport`, which accepts `RedactedProviderRequest` after the real local detector is ready |
| TeamOnPremise provider request | The exact configured HTTPS Hacienda gateway URL | POST only, through the same redacting transport; selected installation profile supplies the route and tenant authorization |
| Team email / job / viewer API | The configured HTTPS Team gateway origin and paths built by `TeamEmailClient` | Only its internal GET/POST operations, authenticated with the host-held gateway credential; IPC arguments are validated references/search DTOs |

Provider transport rejects URL credentials, queries, and fragments. Both HTTP clients
disable environment proxy discovery and automatic redirects. Thus a configured gateway
cannot redirect a request to another host, and proxy environment variables cannot silently
change the route. Team gateway URLs must use HTTPS. Missing or invalid profile, detector,
or gateway configuration keeps provider sending unavailable.

## Limits

This is application-level enforcement for these two Rust HTTP clients. It does not block
other libraries or child processes from opening sockets, control model asset downloads
performed by upstream libraries, prevent DNS/IP changes behind a configured hostname,
prove that a desktop provider app has no direct or auxiliary traffic, or withstand a
compromised OS/process. No “zero egress” or OS-level isolation claim follows. Those require
the independent application/OS matrix and observer described by #133/#143.

Focused synthetic tests reject a different provider destination, a non-POST provider
operation, URL query steering, and plaintext Team gateway URLs. They establish the stated
application boundary only.
