# AgentBridge Rust

A native Windows control center, Windows Agent, Shared Gateway, and local MCP server in one executable.

## Install on Windows

1. Use the AgentBridge Rust x64 setup executable provided by your operator. The private release candidate is built to `artifacts/inno-rust/0.1.1-rc.3/AgentBridge-Rust-Setup-win-x64.exe`. Setup supports Windows 10 version 2004 or later and Windows 11 on x64.
2. Run setup. **Full Pack** is selected by default. It installs the two pinned browser providers and supplies missing prerequisites for this Windows user. Choose **Core** to skip dependency downloads. AgentBridge installs to `%LOCALAPPDATA%\AgentBridge-Rust\App`. Starting at Windows sign-in is optional.
3. Open **AgentBridge Self-host Setup** to set up your own Gateway. The same wizard is available from **Thiết lập self-host** in the control center. To remove the executable, use **Settings → Apps → Installed apps**. Pairing and configuration data live in `%LOCALAPPDATA%\AgentBridge-Rust`.

The installer works without a Rust SDK or .NET runtime. Full Pack downloads require internet access. Allow about 50 MiB with Chrome or Edge, Git, and PowerShell 7 already installed, or up to about 450 MiB with all fallbacks. Some tools use project-specific toolchains or [individual service credentials](#external-providers-in-rust-cục-bộ). The release candidate is unsigned. Compare its SHA-256 with the checksum supplied alongside the installer before running it.

| Where you want to use AgentBridge | Setup |
|---|---|
| ChatGPT on the web with a new Gateway | [Self-host Setup Wizard](#self-host-setup-wizard) |
| ChatGPT with an existing Gateway | [Connect and pair a Windows device](#connect-chatgpt-and-pair-a-windows-device) |
| Codex or another MCP client on the same Windows PC | [Set up local MCP](#one-time-mcp-setup) |
| Your own HTTPS endpoint for ChatGPT | [Host a Shared Gateway](#shared-gateway-in-rust) |

## Self-host Setup Wizard

[Hướng dẫn Auth0 tiếng Việt cho người mới, gồm preset tùy chọn 60 ngày](docs/AUTH0-SETUP-VI.md).

Open **AgentBridge Self-host Setup** from Start. You can also select **Thiết lập self-host** in the control center. This flow runs on your Windows PC. The ngrok Free plan assigns one stable HTTPS development domain, so you can start without buying a domain or renting a VPS. Keep the PC and AgentBridge running while ChatGPT uses the connection. ngrok lists 20,000 HTTP requests and 1 GB outbound data per month, with up to three online endpoints. Browser navigation can show an ngrok interstitial. The wizard checks network health separately from the ChatGPT OAuth and pairing steps. [ngrok Domains](https://ngrok.com/docs/gateway/domains) · [ngrok Free limits](https://ngrok.com/docs/pricing-limits/free-plan-limits)

1. **Kết nối ngrok.** Register and verify your own ngrok account. Open **Your Authtoken**, paste the agent authtoken into the wizard and select **Tìm URL và kiểm tra**. Leave the Gateway URL blank to use the assigned dev domain. The wizard detects ngrok or tries the Microsoft Store package via WinGet, then verifies a temporary HTTPS tunnel using the local ngrok agent API. It remembers the verified Gateway URL and DPAPI-protected authtoken and fills in the `/mcp` URL. If WinGet needs your input or is unavailable, use **Tải ngrok chính thức** and select `ngrok.exe`. To choose a domain manually, use **Dashboard → Domains**, paste the HTTPS origin and run the same check. The optional **Tra domain qua API** action uses a separate ngrok Cloud API access token with `domains:read`. The automatic tunnel check needs only the agent authtoken. [ngrok signup](https://dashboard.ngrok.com/signup) · [Windows download](https://ngrok.com/download/windows) · [Domains dashboard](https://dashboard.ngrok.com/domains) · [Local agent API](https://ngrok.com/docs/gateway/agent/api)
2. **Cấu hình Auth0.** Sign up for Auth0 Free. If onboarding did not create a tenant, use the tenant menu in the dashboard, choose **Create tenant**, name it and select a region. Paste its **Domain** into the wizard. On **Applications → APIs → Create API**, use **Sao chép URL /mcp** for the **Identifier**, choose **RS256**, and add `devices:pair`, `files:read`, `files:write` and `dev:execute` separately under **Permissions**. The wizard can create the API and all four scopes with a short-lived Management API token limited to `create:resource_servers`. Its optional API check uses `read:resource_servers`. In the dashboard, enable **Settings → Advanced → Resource Parameter Compatibility Profile → Compatibility**. Choose an enabled **Connection** and an Auth0 user who can sign in there. For a new database login, open **User Management → Users → Create User**, select the Auth0 database connection and verify the user's email if required. Select **Xác nhận, lưu và chạy**. [Auth0 signup](https://auth0.com/signup) · [Auth0 pricing and quotas](https://auth0.com/pricing) · [Resource parameter profile](https://support.auth0.com/center/s/article/mcp-audience-error-with-auth0)
3. **OAuth client cho ChatGPT.** In ChatGPT web open **Plugins → + → Add custom MCP server**, paste `/mcp`, and select OAuth. Use the pre-registered client option if available. Copy the callback shown for this connection. The wizard can suggest the stable callback when the issuer advertises RFC 9207. Match it against the callback shown by ChatGPT. In Auth0, open **Applications → Applications → Create Application → Single Page Application**. In **Settings**, add the exact URL to **Allowed Callback URLs**. In **Settings → Advanced Settings → Grant Types**, use **Authorization Code** with PKCE S256. If the **Credentials** tab shows an application authentication method, select **None**. Under the API's **Settings → Application Access Policy**, choose per-app authorization for **User-Delegated Access** and deny client-only access. Then under **Application Access**, grant the chosen client all four scopes. With API RBAC enabled, assign the permissions to the intended user as well. The wizard optionally creates the client using `create:clients` and grants the four scopes using `create:client_grants`. The wizard clears the Management API token after each submission and saves the client ID and callback for the same issuer and API. Copy the Client ID into ChatGPT and complete browser sign-in and consent. To enable renewal later, configure both the client refresh-token grant and **Allow Offline Access** on the API. [ChatGPT OAuth and callbacks](https://developers.openai.com/plugins/build/auth) · [Auth0 API access policies](https://auth0.com/blog/developers-guide-api-access-policies-auth0/) · [Auth0 Management API tokens](https://auth0.com/docs/secure/tokens/access-tokens/management-api-access-tokens)
4. **Kết nối ChatGPT và ghép máy.** OpenAI documents full custom MCP support on ChatGPT web for eligible Business, Enterprise and Edu workspaces. Business creation requires an admin or owner. Enterprise and Edu can delegate creation rights. Create and test the connection in the intended workspace with the required permission. In the wizard select **Tạo mã ghép**, call `device_pair` in ChatGPT, then enter the returned confirmation code in **Xác nhận ghép máy**. Use **Kiểm tra kết nối** for TLS, Gateway health, OAuth metadata, WebSocket ingress and agent status. If the saved supervisor was stopped, select **Chạy lại Gateway**. [ChatGPT workspace permissions and setup](https://help.openai.com/en/articles/12584461-connecting-custom-mcp-servers-in-chatgpt)
5. **Full Access trên Windows.** Choose **Bật Full Access…** and confirm on the paired machine. Use **Kiểm tra từng provider** to see the detected catalog. If dependencies are missing, choose **Sửa/Cài Full Pack…**, wait for the agent to reconnect, and check again. Refresh the plugin's tool list in the ChatGPT workspace and call `device_list`. You can keep sample-only access and read `hello.txt` first. Existing OAuth clients may need all four scopes granted and a fresh authorization to use Full Access.

Full Access follows the paired Windows Agent's configuration, file guards, OAuth scopes and existing device roles. Sharing uses the owner invitation and confirmation flow. Existing pairing credentials and standalone self-host settings carry forward. Account signup, tenant creation, OAuth login and plugin creation are browser steps for the user.

Build the private RC with `./packaging/build-rust.ps1 -OutputDirectory artifacts/inno-rust/0.1.1-rc.3`. An in-place update uses the same per-user installer identity. Use **Settings → Apps → Installed apps → AgentBridge Rust → Uninstall** to remove the app. The profile and pairing files live in the per-user data directory.

## Connect ChatGPT and pair a Windows device

Get the HTTPS address of a running Shared Gateway from its operator. The example uses `https://bridge.example.com`. You can use the same Gateway for multiple Windows devices. Keep the Gateway and public HTTPS endpoint running while you use ChatGPT.

### Connect the ChatGPT account

- If your workspace offers **AgentBridge Shared**, install it and complete its OAuth sign-in.
- To register your own connector, open **Plugins → + → Add custom MCP server** in ChatGPT, enter `https://bridge.example.com/mcp`, and choose **OAuth**. Use the OAuth client configuration provided by the Gateway operator. The operator registers any callback required for that connection. Connector creation and sharing depend on your account and workspace permissions. See the [ChatGPT custom MCP setup guide](https://help.openai.com/en/articles/12584461-connecting-custom-mcp-servers-in-chatgpt).

The OAuth account determines which paired devices you see. A new ChatGPT account can use the existing pairings when it connects using the same OAuth identity.

### Pair the Windows computer

1. Open PowerShell and run the following. Use the Gateway's base HTTPS address and the path to your installed executable.

   ~~~powershell
   $agentbridge = Join-Path $env:LOCALAPPDATA 'AgentBridge-Rust\App\agentbridge.exe'
   & $agentbridge pair --gateway-url 'https://bridge.example.com'
   ~~~

2. In ChatGPT Work, select the AgentBridge plugin and ask it to pair the machine with the code displayed in PowerShell. The plugin calls `device_pair` and returns a confirmation code. Enter that confirmation code in the same PowerShell window.
3. Open **AgentBridge Rust** from Start. If setup already left it running, choose **Thoát** from its tray menu and reopen it so it loads the new pairing. The app starts the Windows Agent and keeps it running in the tray.
4. Ask ChatGPT to list the paired computers with `device_list`. When your computer is online, try listing a fixed drive such as `D:\`. Shared accepts absolute paths on saved fixed drives without setting up workspace aliases.

For window, screen, or keyboard tools, enable **Cho phép điều khiển desktop** in **Công cụ → Rust cục bộ**, save with **Lưu và sao chép MCP**, then restart the Windows Agent. Windows permissions and the OAuth scopes govern which operations the connected account can perform.

## Build from source

Install Rust with the MSVC toolchain and the Visual Studio C++ Build Tools. Run a development build and launch the app from the repository.

~~~powershell
cargo build --locked
.\target\debug\agentbridge.exe gui
~~~

To build the Windows x64 setup, install Inno Setup 6 and run `.\packaging\build-rust.ps1`. The file is written to `artifacts\inno-rust\AgentBridge-Rust-Setup-win-x64.exe`.

## Windows interface

Open the native Windows window from the Start menu or by running `agentbridge.exe gui`.

The control center has five pages.

| Page | Functions |
|---|---|
| **Tổng quan** | Check Gateway health and device activation, list online Windows devices, set the default device, copy or open the tunnel endpoint, and open the existing logs. |
| **Ổ đĩa** | View and refresh fixed drives. Add, edit, remove, or import optional workspace aliases in the Rust config, normally at *%LOCALAPPDATA%/AgentBridge-Rust/config.json*. |
| **Công cụ** | Search and filter the Gateway catalog or the native Rust tools. Select desktop tools with Ctrl or Shift, stage them for A, B, or disabled, and choose **Áp dụng** to save through the loopback Gateway. Use **Lưu và sao chép MCP** to save the selected mode and copy the reusable client entry. |
| **Tiến trình** | List the Gateway, agents, tunnels, and ADB processes. Start, stop, or restart this window's Rust Windows Agent and open its logs. |
| **Android** | Detect ADB, list devices, pair and connect through Wireless debugging, and manage this window's Android Agent using the existing AgentBridge Android executable. |

**Ẩn xuống khay** keeps the window's agents running. Double-click the tray icon or launch *agentbridge.exe gui* again to restore the window. **Thoát** in the tray menu closes the window and stops its agents.

On first launch, the control center detects fixed drive letters and saves them at *%LOCALAPPDATA%/AgentBridge-Rust/fixed-drives.json*. The **Ổ đĩa** page reads that list. Choose **Tải lại** to update it after a drive is added, removed, or renamed. `fs_list` can list the visible immediate entries at a saved fixed drive root, such as `D:\`. On a paired Shared Windows Agent, absolute paths on the saved fixed drives also work for file and development tools. The local MCP and legacy Gateway modes use configured workspaces for those operations.

The GUI can show the Gateway management catalog even when the MCP endpoints require OAuth. Put the MCP access token in the launching process's *AGENTBRIDGE_MCP_ACCESS_TOKEN* to load all authorized shards, including Android, for the startup Gateway address. The **Điều khiển .NET** action opens the existing controls for the .NET services, public tunnel, activation, and updates.

## One-time MCP setup

1. In **Công cụ**, choose **Rust cục bộ** to run native tools on this Windows PC. Choose **Gateway** if your local client should forward to an existing AgentBridge Gateway.
2. Select **Lưu và sao chép MCP**. Paste the copied entry into a client that accepts `mcpServers` JSON. The client launches `agentbridge.exe mcp`, which reloads the profile for every new session.
3. Reconnect the client and try `workspace_list` or `window_list` to verify the connection. The latter requires desktop access.

The profile stores the mode, Gateway address, desktop access choice, and workspaces in the same file, normally *%LOCALAPPDATA%/AgentBridge-Rust/config.json*. Change the settings from the GUI and restart the client connection to pick them up. A custom configuration file keeps its *--config* argument in the generated entry.

For **Rust cục bộ**, add a workspace on the **Ổ đĩa** page and select **Cho phép điều khiển desktop** only if you want the Windows tools. For **Gateway**, keep using the Gateway's configured authentication. Provide the OAuth access token to the MCP client process if required.

For Codex CLI, register the installed executable with the saved profile.

~~~powershell
$agentbridge = Join-Path $env:LOCALAPPDATA 'AgentBridge-Rust\App\agentbridge.exe'
codex mcp add agentbridge-rust -- $agentbridge mcp
codex mcp list
~~~

## External providers in Rust cục bộ

Full Pack targets the 187-tool Shared catalog, with 100 built-in definitions and 87 allowlisted external names. The external breakdown is Chrome DevTools 29, Playwright 23, GitHub 22, Memory 9, Context7 2, Fetch 1, and Sequential Thinking 1. The paired Windows Agent advertises tools from those providers after discovery and Full Access confirmation. The default managed browser providers start separate headless sessions, using an installed Chrome or Edge when available. The installer downloads the pinned Playwright Chromium when necessary.

Memory, Fetch, Sequential Thinking, Context7, and GitHub run in Rust. Full Pack uses one private pinned Node runtime for Chrome DevTools and Playwright. Node, private MinGit and private PowerShell 7 downloads are checked against pinned SHA-256 values. npm verifies package integrity from the lockfile, including transitive packages. Playwright uses its locked browser revision and, when needed, the official download pipeline with download-size verification. Git and PowerShell already available on the machine are reused. Rust and other project-specific toolchains are supplied by the project. [Official Node distribution](https://nodejs.org/dist/v24.22.3/) · [Playwright browser downloads](https://playwright.dev/docs/browsers)

An installed launcher and a listed tool describe availability on the machine. GitHub writes, private repositories, and code search need `GITHUB_PERSONAL_ACCESS_TOKEN` and service permissions. Context7 and other public services can impose quotas. Native Chrome target tools that attach to the user's browser still require an approved debug session. Hybrid and the experimental native Browser modes remain opt-in.

The Full Pack choice adds the baseline providers and allowlist entries to an existing config and keeps its custom servers and options. Core skips dependency provisioning and retains existing per-user data on update. Setup shows the current phase and can retry after a failure. Re-running the Full Pack installer or choosing **Sửa/Cài Full Pack…** reuses completed downloads and packages. Uninstall removes the application, while per-user profiles, temporary browser caches, and the downloaded tool pack remain available for reinstalls.

Open **Công cụ**, choose **Rust cục bộ**, select a **Provider MCP**, and click **Bật**. The control center discovers its catalog and groups the tools under the provider name. **Dò công cụ** retries discovery for the selected provider. Use **Lưu và sao chép MCP** to save the local mode and reconnect the MCP client after changing which providers are enabled. Local MCP connections reuse the child processes of enabled external providers over stdio.

Memory, Fetch, Sequential Thinking, Context7, and GitHub run inside AgentBridge Rust under their existing tool names. The default Rust setup downloads Chrome DevTools and Playwright. Memory reads the previous Rust preset's JSONL graph and saves its own graph under *%LOCALAPPDATA%/AgentBridge-Rust/external-mcp/memory/graph.jsonl*. Fetch follows `robots.txt` and accepts public HTTP and HTTPS destinations. Context7 sends queries to its documentation API, with an optional `CONTEXT7_API_KEY` for the account's quota. GitHub uses `GITHUB_PERSONAL_ACCESS_TOKEN` for private repositories, code search, and writes. The local `push_files` tool updates branches only by fast-forward. Explicit `externalMcp.servers` overrides still select the user's configured provider.

The built-in presets are `chrome-devtools`, `playwright`, `puppeteer`, `filesystem`, `git-mcp`, `github-mcp`, `context7`, `memory`, `sequential-thinking`, and `fetch-mcp`. For providers installed separately, the npm presets use [Node.js with npm](https://nodejs.org/en/download) on PATH and install their pinned packages under *%LOCALAPPDATA%/AgentBridge-Rust/external-mcp/packages*. The Python presets use [`uvx` from uv](https://docs.astral.sh/uv/getting-started/installation/) on PATH, and `git-mcp` also uses [Git for Windows](https://git-scm.com/install/windows). Allow time for the first discovery to finish downloading packages. Chrome DevTools requires an available Chrome session and may require browser approval. Set `GITHUB_PERSONAL_ACCESS_TOKEN` or `CONTEXT7_API_KEY` in the Windows Agent or MCP client process when using the corresponding service.

For a portable Node.js runtime, put `node.exe` and its bundled `node_modules/npm` directory under *%LOCALAPPDATA%/AgentBridge-Rust/external-mcp/runtime/node*. AgentBridge uses that runtime before searching PATH. The filesystem preset needs Node.js 22.12 or a newer LTS release.

`externalMcp.enabled` is the list of provider names. `externalMcp.servers` can add a custom provider or override a preset. Each entry specifies an executable `command`, a JSON string array `args`, and optional `workingDirectory`, `inheritEnv`, `initializeTimeoutSeconds`, and `toolCallTimeoutSeconds` fields. Tools retain their provider prefix, for example `chrome-devtools.list_pages`. External processes run with the Windows user's permissions. The built-in `filesystem` preset receives only workspaces configured for writing because that provider exposes write tools. The native filesystem tools continue using the Rust workspace rules.

To try the Rust Chrome DevTools provider, enable `chrome-devtools` and set `externalMcp.nativeChromeDevTools` to `true` in a test configuration, then restart that MCP or Windows Agent process. The Rust catalog includes `list_pages`, `select_page`, `close_page`, `resize_page`, `new_page`, `navigate_page`, `handle_dialog`, `take_snapshot`, `take_screenshot`, `wait_for`, `click`, `hover`, `drag`, `press_key`, `type_text`, `fill`, `fill_form`, `upload_file`, `take_heapsnapshot`, `evaluate_script`, and `emulate`. The Rust provider needs Chrome remote debugging and Chrome's connection approval when prompted. The default Node.js provider supplies the full catalog, including the tools used by higher-level browser workflows. Set the option to `false` to restore the full catalog and call `list_pages` again after switching providers. An explicit `externalMcp.servers.chrome-devtools` entry takes precedence in either mode.

The Rust provider gives each named `isolatedContext` its own browser storage for the life of the local DevTools connection. Navigation waits up to 30 seconds by default and accepts a custom `timeout` of up to 105 seconds. `handle_dialog` responds to JavaScript dialogs reported during navigation or input. `navigate_page` handles `beforeunload` using `handleBeforeUnload` and accepts the prompt by default.

Element actions, evaluation arguments, and element screenshots use UIDs from the latest accessibility snapshot. File uploads, script file I/O, network body exports, and snapshot exports are scoped to the Windows temp directory, matching the default provider connection without MCP roots. Emulation applies to the selected Chrome page and keeps extra HTTP headers across navigation until cleared.

The Chrome Rust provider also offers `list_console_messages`, `get_console_message`, `list_network_requests`, and `get_network_request`. The diagnostic history covers up to three document navigations per tracked tab. Pass a request ID from the list to inspect headers, request and response bodies, and redirects. Collection from out-of-process frames and workers, DevTools issue aggregation, source-mapped stacks, and the selected request in the DevTools Network panel still require compatibility work.

The opt-in Rust provider records Chrome traces through `performance_start_trace` and `performance_stop_trace`. It supports automatic and manual stopping and exports raw JSON or gzip in the Windows temp directory. The Rust analyzer provides document latency, Web Vitals breakdowns, LCP image request discovery, viewport, character encoding, and render-blocking requests.

When the pinned Chrome DevTools MCP 1.14.0 installation is available, Rust passes the recorded trace to its local trace processor. This adds Cache, DOMSize, DuplicatedJavaScript, FontDisplay, ForcedReflow, ImageDelivery, LegacyJavaScript, ModernHTTP, NetworkDependencyTree, SlowCSSSelector and ThirdParties, and supplies the upstream RenderBlocking simulation when the trace has enough data. This processor runs after recording and reads trace contents without contacting Chrome or downloading external source maps. The stop result reports when the processor is missing or exceeds its analysis limits.

Set `AGENTBRIDGE_CRUX_API_KEY` in the Rust provider's environment to include CrUX p75 metrics in trace summaries. The provider sends public page URLs and origins to Google's CrUX API after removing query strings and fragments. It uses the all-device records and displays the URL or origin scope for each metric.

The Lighthouse comparison suite runs twelve Rust audit rules using CDP evidence from the main document and attached child frames, plus an actual same-origin `llms.txt` response. Desktop and mobile navigation and the JSON and HTML reports are exercised on Chrome. The report contains results for the implemented rules across Accessibility, SEO, Best Practices, and Agentic Browsing. Full category scores and the complete Lighthouse report format use the installed Shared provider.

Compatibility for custom comboboxes, post-action event reporting, emulation in isolated frames and workers, snapshot formatting, and DevTools panel selection is still being compared with the Node.js provider.

To try Rust Playwright, enable `playwright` and set `externalMcp.nativePlaywright` to `true` in a test configuration. The preview provides 22 of the 23 Shared Playwright tools, including browser interactions, page JavaScript evaluation, file chooser uploads, drag and drop, and console and network inspection. `browser_run_code_unsafe` remains in the installed provider because its snippets execute against the Playwright server's JavaScript API. Existing `externalMcp.servers.playwright` overrides keep selecting the configured provider.

The `browser_run_code_unsafe` comparison suite also embeds QuickJS and checks a subset of `Page`, `Locator`, and navigation response methods against the pinned provider. The test runtime uses the Rust workspace checks, an allowlisted browser adapter, and memory, time, and call limits. It ships only in tests. Production compatibility still requires the remaining Playwright object model and a validated process boundary for host JavaScript.

The preview starts a temporary headless Chrome profile by default and supports named isolated browser contexts. Under `externalMcp.playwrightProfile`, set `headless`, `executablePath`, an absolute `userDataDir` for a dedicated persistent profile, or `viewport` with CSS pixel `width` and `height`. The viewport applies to the initial tab and new tabs opened through the provider.

For a temporary profile, `storageState` can point to a Playwright JSON file in a configured workspace. It restores cookies and localStorage before the first navigation in the default context and in each new named context. The import currently supports unpartitioned cookies and HTTP(S) origins. IndexedDB, WebAuthn credentials, and combining an import with `userDataDir` remain compatibility gaps.

Element targets accept snapshot references, CSS selectors, chains with `locator` and `filter`, and a subset of Playwright's `getBy` locators. Chains support visibility filters, `and`, and `or`. Role locators can match an accessible name with a Rust-compatible regular expression and choose a match with `nth`, `first`, or `last`. `frameLocator` can scope a lookup to an attached iframe. Frame nodes use a frame-prefixed snapshot reference, with boxes relative to the frame viewport.

Named files use configured workspaces. Relative paths use the sole workspace when one is configured. Writes require a writable workspace. Automatic output files stay in the session's temporary directory, which also handles relative paths when there are no configured workspaces. Drops support a total of 32 MiB of local files. Console and network history each retain up to 10,000 records per tab. Capture starts when AgentBridge attaches to the tab, and newly created out-of-process frames and dedicated workers initialize diagnostics before resuming.

### Shared browser hybrid preview

Set `externalMcp.hybridBrowsers` to `true` in a test configuration to use the Rust browser implementations and delegate `chrome-devtools.lighthouse_audit` and `playwright.browser_run_code_unsafe` to their pinned providers. The default remains the existing browser providers. Explicit `externalMcp.servers` entries still take precedence. The two test-only Lighthouse and QuickJS implementations are retained for comparison.

The hybrid catalog lists both pinned schemas before Node starts. The first delegated call starts Node and attaches it to the same Chrome endpoint. Lighthouse resolves the requested CDP target through Chrome's tab identity. Playwright checks the bound page again before evaluating inline or file-backed code. Hybrid script files must be UTF-8, fit within 1 MiB, and stay inside the provider's working directory.

When isolated Chrome contexts are present, Hybrid starts a scoped Playwright provider bound to the selected tab's Chrome context. Switching contexts reconnects the provider while Chrome retains the Rust-owned tabs, cookies and storage. The scoped provider uses a version-checked adapter for the bundled Playwright MCP 0.0.86. Its Playwright context APIs operate on the selected Chrome context, and raw CDP is limited to reading the current target identity.

Closing the Rust Playwright browser releases its associated provider. A failed or interrupted delegated call returns an error. The next explicit call can reconnect after the bridge verifies the target and context again.

Lighthouse delegation requires a tab without AgentBridge emulation or an active trace. Hybrid identifies tabs with duplicate URLs by CDP identity and fails the call if the verified target closes before execution. The default configuration continues to use the full pinned browser catalogs.

## Local MCP

Configure your MCP client to launch the executable. The example grants read access to one workspace and enables Windows desktop tools.

~~~json
{
  "mcpServers": {
    "agentbridge-rust": {
      "command": "C:\\Users\\YOUR_NAME\\AppData\\Local\\AgentBridge-Rust\\App\\agentbridge.exe",
      "args": ["stdio", "--root", "C:\\AgentBridgeWorkspace", "--desktop"]
    }
  }
}
~~~

Replace `YOUR_NAME` with the Windows profile folder and create the workspace directory first. Use an absolute path to an existing directory. Replace the root flag with *--write-root* to also enable creates, writes, and patches. For multiple workspaces, copy [agentbridge.example.json](agentbridge.example.json) to *agentbridge.local.json*, set each *path* and *writable* value, and pass *--config* with the full path to that file. Use a workspace-relative file path when a single workspace is configured. With multiple workspaces, use *workspace_resolve* to obtain an absolute path.

The MCP client owns the stdio process. It sends requests on standard input and receives protocol messages on standard output. The desktop tools require an interactive Windows session and explicit opt-in with *--desktop* or *"desktop": true*.

## Full Gateway tool catalog

Use *compat* when a stdio MCP client needs all tools enabled in the existing AgentBridge Gateway. The Rust executable lists tools from **A**, **B**, and **Android**, then sends each call to the shard that advertises it. Tool names, schemas, arguments, and result content come from the Gateway. Its individual tool settings, MCP authorization, and device selection apply to forwarded calls.

With the original Gateway running, count the tool exports across all three shards.

~~~powershell
.\target\release\agentbridge.exe catalog --gateway-url http://127.0.0.1:5227
~~~

Configure the MCP client with the following executable and arguments.

~~~json
{
  "mcpServers": {
    "agentbridge-rust": {
      "command": "C:\\Users\\YOUR_NAME\\AppData\\Local\\AgentBridge-Rust\\App\\agentbridge.exe",
      "args": ["compat", "--gateway-url", "http://127.0.0.1:5227"]
    }
  }
}
~~~

Pass the Gateway **base URL**. The executable appends */mcp/a*, */mcp/b*, and */mcp/android/a*. The default address is *http://127.0.0.1:5227*. You can also set *Agent__GatewayUrl* or *gateway.url* in the config file. If the Gateway requires OAuth, provide its MCP **client access token** in the launched process's *AGENTBRIDGE_MCP_ACCESS_TOKEN* environment variable. Provision this separately from the device token used by the SignalR agent. For a Gateway on another machine, use HTTPS.

The Gateway and the devices it routes to provide execution in *compat* mode. Keep the original .NET Windows Agent connected for Windows tools beyond the native list and the existing Android Agent connected for Android tools. The Gateway starts external MCP providers as usual. In the control center, assign any additional desktop tools you want to Connection A or B. The active catalog depends on those assignments and the external providers the Gateway currently advertises.

## Shared Gateway in Rust

The Rust executable can serve the ChatGPT connector, pair Windows devices, and route calls to Rust Windows Agents. To host it, use a Windows host that stays online, a public HTTPS address, and an OAuth provider such as Auth0.

1. Register an OAuth API with the public `/mcp` URL as the audience. Configure the provider to issue RS256 access tokens and grant `files:read`, `files:write`, and `dev:execute` as needed. `dev:execute` is required for pairing and development or desktop tools.
2. Run the Gateway from PowerShell. Use the public origin, canonical OAuth issuer, and API audience for your own deployment.

   ~~~powershell
   $agentbridge = Join-Path $env:LOCALAPPDATA 'AgentBridge-Rust\App\agentbridge.exe'
   $env:Security__PublicBaseUrl = 'https://bridge.example.com'
   $env:Security__OAuth__Authority = 'https://example.us.auth0.com/'
   $env:Security__OAuth__Audience = 'https://bridge.example.com/mcp'
   & $agentbridge shared-server
   ~~~

3. Forward HTTPS traffic from the public host to `127.0.0.1:5230` using a reverse proxy or a tunnel. Preserve the `Authorization` header and forward WebSocket upgrades for `/hubs/agent`. Check that `/healthz` returns `ok` through the public address. An unauthenticated request to `/mcp` should receive an OAuth challenge.
4. Register the ChatGPT connector at `https://bridge.example.com/mcp`, finish sign-in, and [pair the first device](#pair-the-windows-computer). If you use a registered OAuth client, configure its token authentication method to match the provider and add the callback shown by ChatGPT to the provider's allowlist. See the [OpenAI OAuth setup guide](https://developers.openai.com/plugins/build/auth).

Set `AGENTBRIDGE_SHARED_LISTEN` to use a different loopback address or `SharedGateway__DeviceStorePath` to use a different absolute device store path. The default is `%LOCALAPPDATA%\AgentBridge-Rust\SharedGateway\devices.json`. Use a persistent directory accessible to the Gateway account.

When upgrading from a build that used `%LOCALAPPDATA%\AgentBridge`, stop the desktop, Gateway, and Windows Agent before moving `SharedGateway\devices.json` on the host and `shared-gateway.dat` on each paired Windows account into their corresponding paths under `AgentBridge-Rust`. Keep each pairing profile under the same Windows account. Preserve any data at the destination.

Shared publishes the native Rust tools listed below plus the five device management tools. The Windows Agent also reports tools explicitly shared from the providers enabled in `externalMcp.enabled`. Shared discovers external tools from the signed-in account's paired Windows devices and requires `dev:execute` to list or call them. Use `deviceId` to select the target or `device_set_default` to save a default. The default device supplies the catalog when online.

`gateway.externalToolAllowlist` lists the full names of the external tools to share from that computer, such as `memory.search_nodes`. Setup seeds the list on a new profile when the external MCP task is selected. For a manually configured profile, an empty or omitted list keeps providers local to stdio. Restart the Windows Agent after changing provider settings, then refresh the connector's tool list. Provider processes run on the paired Windows device with that Windows user's permissions and credentials. Provision credentials on each device that uses the corresponding service.

## Troubleshooting setup

| Symptom | Check |
|---|---|
| `NO_ACTIVE_DEVICE` | Start AgentBridge Rust on the paired PC, confirm the Gateway is reachable, and check `device_list` while signed in to the expected OAuth account. |
| Pairing code expired | Run the pairing command again and use the newly displayed code. |
| Connector cannot sign in | Confirm `/mcp` is on the public HTTPS address. Check the OAuth issuer, API audience, callback URL, and account permissions. |
| A fixed drive has changed | On the target PC, go to **Ổ đĩa → Tải lại**. Use an absolute path such as `D:\Projects`. |
| PowerShell tools fail | Confirm PowerShell 7 is available as `pwsh.exe` and AgentBridge is running as a regular Windows user. |
| An external tool is missing | Enable its provider, install its dependencies, refresh the catalog, and check `gateway.externalToolAllowlist` when using Shared. |

The Rust Windows Agent writes diagnostics under `%LOCALAPPDATA%\AgentBridge-Rust\logs`. In the control center, open **Tiến trình → Mở log Rust**.

## Rust worker with the .NET Gateway

Start the original Gateway using its usual configuration. Connect the Rust agent using the device ID provisioned for the Rust instance. The agent accepts the existing *Agent__GatewayUrl*, *Agent__DeviceId*, *Agent__DisplayName*, and device token environment variables. Set *LOCALMCP_AGENT_TOKEN* when device authentication is enabled.

~~~powershell
$env:Agent__GatewayUrl = 'http://127.0.0.1:5227'
$env:Agent__DeviceId = 'agentbridge-rust-local'
.\target\release\agentbridge.exe gateway --root 'C:\AgentBridgeWorkspace' --desktop
~~~

Use HTTPS for a Gateway on another machine. Once registered, activate the Rust device through the Gateway's existing provisioning flow and select it explicitly if several Windows agents are online. Keep the MCP client pointed at the Gateway's existing connector URL. The Gateway applies its normal client scopes, activation, and license checks. It advertises the existing tool catalog, and commands outside the native list below return *UNSUPPORTED_COMMAND* on the Rust device.

## Native tool coverage

| Area | Tools |
|---|---|
| Workspaces | *workspace_list*, *workspace_resolve* |
| Files | *fs_read*, *fs_read_range*, *fs_batch_read*, *fs_stat*, *fs_batch_stat*, *fs_list*, *fs_tree*, *fs_search*, *fs_search_context*, *fs_write*, *fs_patch*, *fs_batch_patch*, *fs_mkdir*, *fs_delete*, *fs_rmdir*, *fs_copy*, *fs_move* |
| Git | *git_status*, *git_diff*, *git_log*, *git_show*, *git_restore_file*, *git_refresh_index*, *git_push*, *repo_task_checkpoint* |
| PowerShell 7 | *powershell_exec*, *powershell_exec_visible*, *powershell_start*, *powershell_status*, *powershell_cancel* |
| Windows | *app_resolve*, *app_open*, *app_launch*, *app_close*, *window_list*, *window_focus*, *window_move*, *window_close*, *window_wait*, *process_list*, *process_wait*, *process_kill*, *file_dialog_set_path* |
| Chrome targets | *chrome_targets_list*, *chrome_target_snapshot*, *chrome_target_evaluate* |
| Developer workflows | *project_verify*, *dev_session_run*, *process_tree_supervisor*, *browser_extension_inspect*, *dom_event_trace*, *extension_dev_workflow*, *visual_regression_compare* |
| Screenshots and pointer | *screen_screenshot*, *window_screenshot*, *screen_click*, *screen_double_click*, *screen_right_click*, *screen_scroll*, *screen_drag*, *window_click*, *window_drag* |
| Held input | *mouse_down*, *mouse_up*, *key_down*, *key_up*, *hold_extend*, *release_all* |
| UI Automation and keyboard | *ui_tree*, *ui_find*, *ui_click*, *ui_type_text*, *ui_hotkey*, *ui_focus*, *ui_get_state*, *ui_get_value*, *ui_set_value*, *ui_get_text*, *ui_toggle*, *ui_expand_collapse*, *ui_select*, *ui_range_value*, *ui_scroll*, *ui_wait*, *ui_grid_read*, *ui_grid_select* |
| Clipboard | *clipboard_get*, *clipboard_set* |

Files use UTF-8 with a 2 MiB read limit and a 512 KiB write limit. Changing an existing file requires its SHA-256. Directory junctions, symbolic links, and hard-linked files are excluded from file operations. The window screenshot is a crop of the visible desktop, so put the target window in front of overlapping windows before capturing it. UI Automation tree and find calls return bounded control metadata, and *ui_click* uses the control's Invoke pattern.

Git reads authorized file paths inside a supported local repository. Diff and show accept literal repository-relative paths. PowerShell commands require an allowed writable working directory and a non-elevated Windows Agent. Their child processes use the Windows user's OS permissions and require PowerShell 7 on the target device.

Application discovery searches Windows App Paths, system directories, and common installation locations. Set `appLaunch.aliases` to map short names to installed executable paths. Set `appLaunch.allowedExecutables` to authorize additional absolute paths for `app_launch`.

Git push uses a configured HTTPS remote and credentials already available to Git Credential Manager. Visible PowerShell runs as the desktop user. Dev session health checks use local addresses. Chrome target commands use the local `DevToolsActivePort` endpoint and Chrome's connection approval. The higher-level browser workflows use the Chrome DevTools MCP provider and honor the worker's external tool allowlist on Shared.

The cloned [.NET implementation](README.md) includes the WPF control center, Android ADB agent, PowerShell sessions, Git tools, Chrome integration, and extended desktop tools. Use the .NET Windows agent for commands beyond the native list.

## Holding Windows input

Enable desktop access and obtain the foreground handle from `window_list`. Down calls never activate a window. Both accept `expectedProcessId` and `expectedWindowTitle` for stricter identity checks. Mouse coordinates are physical screen pixels and must hit the foreground window. An optional `monitorIndex` checks the display.

| Tool | Example arguments for stdio |
|---|---|
| `key_down` | `{"expectedForegroundWindowHandle":"0x1234","key":"Shift","leaseMs":15000}` |
| `mouse_down` | `{"expectedForegroundWindowHandle":"0x1234","x":450,"y":320,"button":"left"}` |
| `hold_extend` | `{"button":"left","leaseMs":60000}` |
| `mouse_up` | `{"button":"left"}` |
| `key_up` | `{"key":"Shift"}` |
| `release_all` | `{}` |

Use one key per call, using the names supported by `ui_hotkey`, including Ctrl, Alt, Shift and Win. Buttons are left (default), middle and right. Each down and renewal grants 1–60,000 ms, default 10,000 ms. Renew exactly one key or button before expiry. Renewal sets a new deadline from now, with no cumulative limit. A lost hold returns `HOLD_NOT_FOUND` on renewal. Release calls return a count and are safe to repeat even after focus changes. Call `release_all` in cleanup.

One input session can hold multiple controls on the same foreground window. Move a held button with `screen_drag` or `window_drag` using that button and the current point as the start. The drag leaves the button down and stops if the hold ends. Ordinary drags still press and release. A conflicting click, hotkey or second owner receives `INPUT_BUSY`.

Stdio binds ownership to the connection. Rust Shared HTTP is stateless. Omit `inputSession` on the first down, then pass the returned private `inputSession` and the same `deviceId` to subsequent input calls, including drag and cleanup. The Gateway scopes it to the authenticated account, device and live agent connection. A completed HTTP request does not signal disconnection. If a client silently disappears between calls, the current lease bounds the hold.

The watchdog checks deadlines, foreground identity and interactive desktop independently of tool execution. Cancellation, detected transport loss, revoked access and normal shutdown trigger cleanup. The agent refuses already pressed controls and yields ownership when it observes outside input on that control. Failed releases remain pending for retry while the process is running. A forced process kill or an OS that blocks injection can prevent cleanup.

## Checks

~~~powershell
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
~~~

The two connection modes follow the relevant protocol specifications. [MCP transport and tool specification](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports) and [ASP.NET Core SignalR Hub Protocol](https://github.com/dotnet/aspnetcore/blob/main/src/SignalR/docs/specs/HubProtocol.md).
