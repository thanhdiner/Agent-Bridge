# Gemini screenshot URLs on the Rust Shared Gateway

## Managed Shared host

The Release GUI can run an optional Cloudflare image tunnel alongside the existing MCP tunnel. The original `/mcp` and `/pin/mcp` URLs and OAuth issuer stay on the Shared host. The second hostname serves individual short-lived images only. Never route an old Lab OAuth endpoint to a paired desktop.

For the locally configured Shared host, place the following two files in the AgentBridge-Rust data directory. Keep both outside packages and source control. The Setup Wizard and Debug GUI do not auto-enable this option.

- `gemini-images.json` contains `{"gateway":"https://mcp.example.com","origin":"https://images.example.com"}`. The gateway must match the configured host. Use a dedicated image hostname with no port, path, query or credentials.
- `gemini-images.yml` is a locally managed cloudflared config with a tunnel ID and existing credential file reference. Match only the image hostname and path `^/capture/[A-Za-z0-9_-]{43}$`, forward to `http://127.0.0.1:5230` with the original Host, and return 404 for everything else. Validate ingress before restart. The GUI uses the installed cloudflared executable under Program Files (x86) and discards its output.

The managed GUI sets the feature flag and `AGENTBRIDGE_GEMINI_IMAGE_ORIGIN` for its own Gateway child. This mode requires an authenticated PIN session with an exclusively allowlisted Gemini redirect set and the exact Google user agent. Other sessions retain PNG responses without URLs. A separate owner approval is required for the 44-tool scope. Reconnecting an existing 21-tool OAuth client can preserve the old scopes. Verify the consent page and tool list.

To disable, move the two opt-in files out of the data directory and restart the managed host with image environment overrides unset. Verify the original clients and tool count. The previous binary can be restored independently of the PIN vault. Never restore stale refresh-token state as part of a binary rollback.

## Isolated test gateway

The feature defaults to off. Set `AGENTBRIDGE_GEMINI_SCREENSHOT_URLS=1` only in the test gateway process before starting `agentbridge.exe shared-server`. With the option unset the image route and cache are absent. No MCP tool, input schema or scope is added.

The [Google Connected Apps MCP flow](https://developers.google.com/connected-apps/mcp/mcp-flow) documents `User-Agent: Google`. Exactly one matching header selects the format on an authenticated call to `/mcp` or `/pin/mcp`. The header is spoofable and grants no access. Existing desktop checks and the original device grant apply.

Successful `screen_screenshot`, `window_screenshot` and supported actions returning authorized auto screenshots retain their PNG content block and structuredContent. Only the JSON in the text block gains these fields.

- `imageUrl` is an HTTPS GET capability under the dedicated image origin when configured, otherwise under the validated `Security__PublicBaseUrl`. The gateway ignores Host and forwarded headers for URL construction.
- `imageUrlExpiresAt` is UTC Unix time in seconds, at most 90 seconds from issuance and capped by access token expiry.
- `imageUrlInstruction` tells the agent to fetch the PNG without forwarding credentials or disclosing the URL.

## Security and lifetime

Anyone who obtains a link can fetch its single PNG while valid. Do not paste it into chat, logs or tickets. The VM needs no OAuth token. Each link uses an independent random 256-bit secret. The gateway stores a SHA-256 digest, PNG and authorization checks in RAM. At most 16 images and 24 MiB of PNG payloads are cached, with a 6 MiB per-image limit and oldest-first eviction. Expiry is enforced at lookup and a two-second sweep drops expired entries even without traffic. Restart invalidates all links.

GET checks the original grant, local approval where applicable, session validity for PIN OAuth, and expiry. A rotated or revoked PIN access token invalidates its links. Auth0 uses locally verified JWTs. Upstream revocations that the gateway has not learned about cannot invalidate an offline JWT immediately. Device unpairing and grant revocation apply locally. Unknown, expired and denied capabilities return an empty 404. Responses carry private, no-store. Revocation cannot recall data already downloaded.

The gateway adds no image or URL persistence or logging. Disable proxy and tunnel request inspection, path logging, body capture, disk buffering and caching for both MCP and image traffic before enabling. Check the client's own retention policy. If these controls cannot be guaranteed, use synthetic images only.

## Test plan

1. Use a dedicated HTTPS hostname, unused loopback port (`AGENTBRIDGE_SHARED_LISTEN`), separate `SharedGateway__DeviceStorePath`, test OAuth configuration and a disposable paired fixture. Keep all production endpoints, credentials and processes untouched. Route the MCP endpoint, its OAuth paths and GET /capture/{token} to that same process.
2. Run `cargo check --locked` and `cargo test --locked --bin agentbridge -- shared::images:: shared::tests::gemini dcr_accepts_exact_gemini`. These use loopback with an in-memory synthetic worker. HTTPS origin construction is checked separately from the loopback download.
3. For a live trial use Gemini Task Mode with Internet access. Put a random code only in the synthetic PNG pixels. Have the VM fetch the URL privately and report the code. Verify against a separate fixture and record elapsed time and result only. Repeat for an auto screenshot and check a revoked link and a link older than 90 seconds. Never put the expected code in MCP metadata. Treat an unfetched link or a displayed widget as unverified.
4. Repeat with the flag unset and with GPT and AGY to confirm the original result. Shut down only the isolated test gateway and its ingress.
