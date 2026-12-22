# AgentBridge

[Build and run the native Windows edition](README-Rust.md).
[Hướng dẫn Auth0 tiếng Việt cho người mới](docs/AUTH0-SETUP-VI.md).

A Windows-first MCP bridge that lets AI agents inspect, control, and automate a real desktop through guarded filesystem, process, window, screen, UI Automation, clipboard, and PowerShell tools.

> **Status:** active development. Tool schemas and configuration may still change.
>
> The repository is named AgentBridge, while the current .NET projects and namespaces still use the internal `LocalMcp.*` name.

## Why AgentBridge exists

Browser automation is not enough when an agent must work with Notepad, terminals, media players, desktop IDEs, native dialogs, or applications that expose incomplete accessibility data.

AgentBridge provides a local execution layer between an MCP client and a Windows desktop. It prefers structured Windows UI Automation when possible, then falls back to guarded screenshots and coordinate input when an application does not expose a useful accessibility tree.

The bridge is designed around explicit boundaries:

- the MCP client talks only to the Gateway;
- the Gateway authenticates the client and applies scope policies;
- the Windows Agent performs local work through SignalR commands;
- filesystem access is restricted by configured roots;
- desktop input can be guarded by window handle, process ID, title, and foreground state;
- screenshots are returned as in-memory PNG data instead of temporary image files.

## Core capabilities

| Area | What AgentBridge can do | Representative tools |
|---|---|---|
| Desktop observation | List windows, capture the full virtual desktop, one monitor, a region, or one window, with bounds and DPI metadata | `window_list`, `screen_screenshot`, `window_screenshot` |
| Structured UI Automation | Inspect controls, find elements, read text and state, set values, click, select, toggle, scroll, focus, expand, and wait | `ui_tree`, `ui_find`, `ui_get_text`, `ui_click`, `ui_select`, `ui_toggle`, `ui_scroll`, `ui_wait` |
| Coordinate fallback | Click, double-click, right-click, drag, and scroll only while the expected window remains foreground | `screen_click`, `screen_double_click`, `screen_right_click`, `screen_drag`, `screen_scroll` |
| Window control | Focus, move, resize, drag, click, wait for, and close top-level windows | `window_focus`, `window_move`, `window_drag`, `window_click`, `window_wait`, `window_close` |
| Applications and processes | Resolve installed apps, launch or open them, wait for processes, list processes, and terminate an exact guarded PID | `app_resolve`, `app_launch`, `app_open`, `app_close`, `process_wait`, `process_list`, `process_kill` |
| Text and native dialogs | Read or replace clipboard text, send guarded key chords, type text, and set paths in Open or Save dialogs | `clipboard_get`, `clipboard_set`, `ui_hotkey`, `ui_type_text`, `file_dialog_set_path` |
| Files, workspaces, and Git | Discover portable workspace aliases, resolve relative paths, read, search, patch, copy, move, delete, inspect Git state and history, and verify projects inside configured roots | `workspace_list`, `workspace_resolve`, `fs_read`, `fs_search_context`, `fs_batch_patch`, `git_status`, `git_diff`, `git_log`, `project_verify` |
| PowerShell | Run bounded PowerShell 7 commands, start observable sessions, poll status, and cancel process trees | `powershell_exec`, `powershell_start`, `powershell_status`, `powershell_cancel` |
| Developer workflows | Build and diagnose extensions, trace DOM activity, supervise process trees, run repository dev sessions, compare UI captures, and save lightweight task checkpoints | `extension_dev_workflow`, `browser_extension_inspect`, `dom_event_trace`, `process_tree_supervisor`, `dev_session_run`, `visual_regression_compare`, `repo_task_checkpoint` |
| Chrome DevTools MCP | Attach to the currently opened Chrome profile through `chrome-devtools-mcp --autoConnect`, cache the discovered tools, and reuse one persistent MCP session | `chrome-devtools.*` |
| Chrome extension targets | Inspect live extension side panels, service workers, and iframe targets through a persistent CDP connection to the same Chrome instance | `chrome_targets_list`, `chrome_target_snapshot`, `chrome_target_evaluate` |
| Android over ADB | Discover a paired Android phone, inspect state and UI hierarchy, capture screenshots, tap, swipe, type safe text, press allowlisted keys, and open apps | `android_device_list`, `android_get_state`, `android_screenshot`, `android_ui_tree`, `android_tap`, `android_swipe` |

The Gateway currently registers the complete tool surface from `src/LocalMcp.Gateway/Mcp/`. Aliases such as `ui_get_text` and `ui_hotkey` keep the public API readable while reusing the existing execution core.

Chrome DevTools tools are proxied from the external `chrome-devtools` MCP server and are namespaced as `chrome-devtools.<tool>` to avoid conflicts with local AgentBridge tools.

`chrome_targets_list` covers targets missing from the upstream page picker, including live side panels and extension service workers. Pass a `targetId` to `chrome_target_snapshot` to get frame IDs and accessibility nodes; pass that target ID and optionally a `frameId` to `chrome_target_evaluate` to run a JavaScript function. Cross-origin frames running in a separate process appear as their own targets. These tools require the `dev:execute` scope and reuse one CDP connection after Chrome's remote-debugging approval. Set `AGENTBRIDGE_CHROME_USER_DATA_DIR` if Chrome uses a non-default user-data directory.

### Developer workflow profiles

`dev_session_run` reads repository-local profiles from `.agentbridge/dev-sessions.json`. The `init` action creates a small template. A profile may start up to 12 commands and define up to 20 HTTP or TCP health checks:

```json
{
  "profiles": {
    "default": {
      "commands": [
        { "name": "app", "command": "npm run dev", "workingDirectory": "." }
      ],
      "healthChecks": [
        { "name": "web", "url": "http://localhost:3000" },
        { "name": "api", "host": "127.0.0.1", "port": 5227 }
      ]
    }
  }
}
```

Runtime logs and visual captures are written under `.agentbridge/sessions/` and `.agentbridge/visual-regression/`; both are ignored by Git. `repo_task_checkpoint` stores only branch, HEAD, changed-file status/path metadata, a short note, and a test summary in `.agentbridge/checkpoints.jsonl`. It never stores full diffs, debounces identical saves for 10 seconds by default, and retains 200 entries by default.

The extension workflow, extension inspector, DOM tracer, and visual regression tools require the Chrome DevTools MCP connection and permission to access the current Chrome profile.

## Requirements

- Windows with an interactive desktop session
- [.NET 8 SDK](https://dotnet.microsoft.com/download/dotnet/8.0)
- PowerShell 7 (`pwsh.exe`) for PowerShell tools
- An MCP client that supports Streamable HTTP
- An OAuth/OIDC provider when enabling desktop execution tools

The verified development path is Windows. A macOS or Linux desktop agent is not implemented. The Gateway is built with ASP.NET Core, but gateway-only cross-platform deployment is not currently documented or tested by CI.

## Quick Start

### One shared Gateway for multiple ChatGPT accounts

AgentBridge Desktop can connect directly to a shared .NET Gateway. An operator sets up one HTTPS hostname and one OAuth API. The Windows agent makes an outbound connection to that host.

On the Gateway host, set these ASP.NET Core environment variables for the shared instance. The example values below are placeholders.

| Variable | Example |
|---|---|
| `SharedGateway__Enabled` | `true` |
| `SharedGateway__DeviceStorePath` | `C:\AgentBridgeData\devices.json` |
| `Security__AuthenticationEnabled` | `true` |
| `Security__PublicBaseUrl` | `https://bridge.example.com` |
| `Security__OAuth__Authority` | `https://your-tenant.us.auth0.com/` |
| `Security__OAuth__Audience` | Your Auth0 API Identifier |
| `Security__OAuth__RequiredScopes__0` | `files:read` |
| `Security__OAuth__RequiredScopes__1` | `files:write` |
| `Security__OAuth__RequiredScopes__2` | `dev:execute` |

Use one Gateway process with a persistent, access-controlled directory for the device store. The HTTPS reverse proxy must forward WebSocket traffic for `/hubs/agent` and preserve the `Authorization` header. Configure the app's MCP URL as `https://bridge.example.com/mcp` and use the OAuth API above, including `dev:execute` for pairing.

To run the shared and standalone Gateway under one hostname, point the HTTPS ingress at the shared Gateway and set `SharedGateway__LegacyGatewayUrl` to the standalone Gateway's loopback URL, for example `http://127.0.0.1:5227`. The shared Gateway forwards the standalone MCP routes and their OAuth discovery metadata. The two gateways need distinct OAuth issuers for this configuration and standalone A/B must require OAuth. The shared endpoint continues serving `/mcp` and Windows-agent pairing on the public hostname.

Set `-SharedGatewayUrl https://bridge.example.com` when packaging the Windows installer to prefill the address for everyone who installs it. For a Debug trial, set `AGENTBRIDGE_SHARED_GATEWAY_URL` before launching Desktop or enter the address in the pairing dialog.

1. Connect the AgentBridge app in ChatGPT and complete OAuth sign-in.
2. Open **Connect to ChatGPT** in AgentBridge Desktop and generate a pairing code.
3. Ask the connected AgentBridge app in ChatGPT to pair the computer with that code. Enter the returned confirmation code in the Windows dialog.
4. Leave AgentBridge Desktop running in the tray. It reconnects to the shared Gateway using its saved device credential.

Use `device_list`, `device_set_default`, and `device_unpair` from ChatGPT to manage the devices on your account. Pairing authorizes a device in shared mode. The standalone Gateway uses its existing activation flow. Shared mode serves Windows tools that dispatch to the paired agent. Android, Gateway-hosted browser sessions, and external MCP providers are available in standalone mode.

The shortest safe path is to build the solution, configure one dedicated directory, start the Gateway, then start the Windows Agent.

### 1. Clone and build

```powershell
git clone https://github.com/thanhdiner/Agent-Bridge.git
cd Agent-Bridge
dotnet restore .\LocalMcp.sln
dotnet build .\LocalMcp.sln -c Release --no-restore
```

### 2. Create a restricted working directory

```powershell
New-Item -ItemType Directory -Force C:\AgentBridgeWorkspace | Out-Null
```

Do not begin with an entire drive in `WritableRoots`. Start with one disposable workspace, test the policies, then expand deliberately.

### 3. Start the Gateway

Open terminal 1:

```powershell
$env:ASPNETCORE_ENVIRONMENT = "Development"
dotnet run --project .\src\LocalMcp.Gateway -c Release --no-build
```

The default development profile listens on `http://localhost:5227`.

### ChatGPT custom connectors

The standalone Gateway offers separate MCP endpoints for the A and B assignments and one endpoint for their combined catalog. Use the corresponding public HTTPS address when connecting from ChatGPT.

| Connector name | URL |
|---|---|
| AgentBridge A | `http://localhost:5227/mcp/a` |
| AgentBridge B | `http://localhost:5227/mcp/b` |
| AgentBridge A+B | `http://localhost:5227/mcp/all` |
| AgentBridge Android A | `http://localhost:5227/mcp/android/a` |

Use the Desktop app's **Tools** screen to assign enabled tools to Connection A, Connection B, or None. Each connection can expose up to 150 enabled tools; the combined total across both connections can be higher.

The `/mcp/all` endpoint applies the standalone Gateway's auth policies and includes tools enabled in either A or B. Use `/mcp` on the shared Gateway to pair Windows devices. The separate Android endpoint `/mcp/android/a` serves `android_*` tools and has its own catalog.

### Chrome DevTools MCP for the current Chrome profile

AgentBridge includes an external MCP client for Chrome DevTools. The default configuration starts one persistent `chrome-devtools-mcp` process and connects with `--autoConnect`:

```json
{
  "ExternalMcp": {
    "Servers": {
      "chrome-devtools": {
        "Command": "cmd",
        "Args": ["/c", "npx", "-y", "chrome-devtools-mcp@latest", "--autoConnect"]
      }
    }
  }
}
```

Setup:

1. Open Chrome with the target profile.
2. Go to `chrome://inspect/#remote-debugging`.
3. Enable **Allow remote debugging for this browser instance**.
4. Start the Gateway.
5. When Chrome shows the remote debugging permission dialog, click **Allow**.

After permission is allowed, AgentBridge owns one persistent Chrome CDP connection shared by `chrome-devtools.*` and `chrome_target_*` tools. The Chrome DevTools MCP process connects through a private loopback relay instead of opening a second Chrome connection. Switching tools, canceling a request, or restarting that MCP process preserves the approved browser connection. AgentBridge does not spawn `chrome-devtools-mcp` per tool call or reconnect per action. Restarting Chrome or the Gateway, or losing the browser connection, can still require a new Allow because Chrome grants consent per connection.

Health check:

```powershell
Invoke-RestMethod http://localhost:5227/healthz/chrome-devtools
```

The health check verifies that Node and `npx` are available, starts the configured Chrome DevTools MCP server if needed, initializes MCP, and runs `list_tools`. It reports clear setup errors for missing Node or `npx`, Chrome not running, remote debugging not enabled, permission denial, timeout, and MCP process crashes.

Security note: `--autoConnect` can access tabs and data in the current Chrome profile. This is the default because it is useful for working with your active browser session. A safer isolated-profile mode can be added later for workflows that do not need current-profile tabs, cookies, or logged-in state.

### 4. Start the Windows Agent

Open terminal 2:

```powershell
$env:ASPNETCORE_ENVIRONMENT = "Development"
$env:Agent__DeviceId = "development-machine"
$env:Agent__GatewayUrl = "http://localhost:5227"
$env:FileAccess__AllowedRoots__0 = "C:\AgentBridgeWorkspace"
$env:FileAccess__WritableRoots__0 = "C:\AgentBridgeWorkspace"
$env:Workspaces__Aliases__main__Path = "C:\AgentBridgeWorkspace"
$env:Workspaces__Aliases__main__Writable = "true"
$env:AppLaunch__AllowedExecutables__0 = "notepad.exe"

dotnet run --project .\src\LocalMcp.Agent.Windows -c Release --no-build
```

A successful first connection produces Agent and Gateway logs showing that the SignalR connection started and the device registered.

### 5. Pair and start an Android phone over Wi-Fi

Android 11 or newer can pair without a USB cable. Enable **Developer options → Wireless debugging → Pair device with pairing code**, then run:

```powershell
adb pair 192.168.1.50:37123
adb connect 192.168.1.50:41277
adb devices
```

Use the connected serial reported by `adb devices` to start the independent Android process:

```powershell
.\run-android-agent.bat 192.168.1.50:41277 http://127.0.0.1:5227
```

Equivalent environment-based startup:

```powershell
$env:AndroidAdb__Serial = "192.168.1.50:41277"
$env:AndroidAdb__GatewayUrl = "http://127.0.0.1:5227"
dotnet run --project .\src\LocalMcp.Agent.AndroidAdb
```

The generated device id is stable for the ADB serial (for example `android-192.168.1.50-41277`). Set `AndroidAdb__DeviceId` to override it. The Android process is not started by the Desktop app or existing installer, so a phone disconnect or ADB failure cannot stop the Windows Agent.

Connect the MCP client to `http://localhost:5227/mcp/android/a`. When exactly one Android device is online, tool calls may omit `deviceId`; with multiple phones, call `android_device_list` and pass the selected id. Execution tools still require the Gateway's `dev:execute` authorization and normal device activation/license checks.

Do not expose an ADB port directly to the public Internet. Wireless ADB should stay on a trusted LAN or a controlled private VPN.

### Desktop control center

Run the WPF control center:

```powershell
.\run-desktop.bat
```

The launcher builds the full solution before starting Desktop, keeping the Gateway, Windows Agent, and shared contracts in sync. Exit the running Desktop app from its system tray before rebuilding. Building only the Desktop project can leave its managed services on older binaries that do not support newly exposed tools.

On startup, the Desktop app creates a stable machine identity, discovers or starts the local Gateway and Windows Agent, and probes their real health every three seconds. The **Overview** screen shows service state, process ownership, device ID, loopback endpoint, last check time, and log location. It also provides **Refresh**, **Open logs**, and **Restart services** actions.

The **Workspaces** screen lets the user add, edit, and remove aliases with a folder picker and read-only or read/write access. It saves machine-local configuration atomically to:

```text
%LOCALAPPDATA%\AgentBridge\config.json
```

The Desktop app also creates `%LOCALAPPDATA%\AgentBridge\device.json` and writes `desktop.log`, `gateway.log`, and `agent.log` under `%LOCALAPPDATA%\AgentBridge\logs`. Saving a workspace automatically restarts a managed Windows Agent. An externally started Agent is left untouched and the UI requests a manual restart.

Closing the window hides AgentBridge to the system tray while managed services continue running. Choosing **Exit** stops only processes started by that Desktop session. Existing external Gateway or Agent processes are adopted for status reporting and never terminated.

### Current-user Windows installer

Build the installer for the Desktop app plus managed Gateway and Agent services:

```powershell
.\scripts\build-installer.ps1
```

The output is written to:

```text
artifacts\inno\AgentBridgeSetup-win-x64.exe
```

Run the setup executable on the destination machine. For a ZIP distribution containing the installer scripts and published payload, extract it and run:

```powershell
.\Install-AgentBridge.cmd
```

Both installers provision the ten external MCP providers for the current user. The first install needs internet access to download Node.js, uv, Python, MinGit, and the provider packages into `%LOCALAPPDATA%\AgentBridge\external-mcp`. Setup reuses packages already installed at the requested versions. Gateway uses the installed launchers and discovers their tools at startup. External filesystem tools start with `%LOCALAPPDATA%\AgentBridge\ExternalWorkspace`. The existing permission and tool assignment settings still control MCP exposure. Chrome DevTools still needs Chrome and may request permission to connect. Providers such as GitHub may need credentials for their calls.

If provisioning is interrupted, rerun setup or run `install-external-mcp.ps1` from `%LOCALAPPDATA%\AgentBridge\App` and then restart Gateway. The ZIP installer supports `-NoDesktopShortcut` and `-NoLaunch`.

> **Important:** with client authentication disabled, filesystem read and write policies can run in local development, but `dev:execute` is intentionally denied. Desktop control, screenshots, process control, application control, and PowerShell tools require authenticated access with the `dev:execute` scope.

## Enable full desktop automation

Full desktop execution requires two separate authentication layers:

1. OAuth/OIDC protects MCP clients calling the Gateway.
2. A shared device token protects the Windows Agent connecting to the SignalR hub.

Use the same device token in the Gateway and Agent processes, but never commit it to JSON files.

### Gateway environment

```powershell
$env:ASPNETCORE_ENVIRONMENT = "Development"
$env:Security__AuthenticationEnabled = "true"
$env:Security__PublicExposure = "false"
$env:Security__PublicBaseUrl = "http://localhost:5227"
$env:Security__OAuth__Authority = "https://YOUR-TENANT.example.com/"
$env:Security__OAuth__Audience = "https://agentbridge.local"

$env:AgentSecurity__AuthenticationEnabled = "true"
$env:LOCALMCP_AGENT_TOKEN = "REPLACE_WITH_A_LONG_RANDOM_TOKEN"

dotnet run --project .\src\LocalMcp.Gateway -c Release
```

### Agent environment

```powershell
$env:ASPNETCORE_ENVIRONMENT = "Development"
$env:Agent__DeviceId = "development-machine"
$env:Agent__GatewayUrl = "http://localhost:5227"
$env:AgentSecurity__AuthenticationEnabled = "true"
$env:LOCALMCP_AGENT_TOKEN = "REPLACE_WITH_THE_SAME_TOKEN"

$env:FileAccess__AllowedRoots__0 = "C:\AgentBridgeWorkspace"
$env:FileAccess__WritableRoots__0 = "C:\AgentBridgeWorkspace"
$env:Workspaces__Aliases__main__Path = "C:\AgentBridgeWorkspace"
$env:Workspaces__Aliases__main__Writable = "true"
$env:AppLaunch__AllowedExecutables__0 = "notepad.exe"

dotnet run --project .\src\LocalMcp.Agent.Windows -c Release
```

The OAuth access token used by the MCP client needs the appropriate scopes:

| Scope | Grants |
|---|---|
| `files:read` | Filesystem and Git inspection tools |
| `files:write` | File creation, patching, moving, copying, and deletion inside writable roots |
| `dev:execute` | Desktop, process, application, screenshot, PowerShell, and project verification tools |

For an internet-facing Gateway, use HTTPS, enable both authentication layers, and set `Security:PublicExposure=true`. Startup is rejected outside Development when public exposure is enabled without client authentication.

## Configuration reference

AgentBridge uses standard .NET configuration. The Windows Agent automatically loads `%LOCALAPPDATA%\AgentBridge\config.json` after tracked app settings. Environment variables using `__` as the section separator are applied again afterward, so they remain the highest-priority machine override.

The Desktop app owns workspace aliases plus their managed `AllowedRoots` and `WritableRoots`. It preserves unrelated JSON settings and manually configured roots while replacing roots previously managed by removed or edited workspaces.

| Setting or variable | Required | Default | Purpose |
|---|---:|---|---|
| `Agent__DeviceId` | Agent | none | Stable device identifier used by Gateway routing |
| `Agent__GatewayUrl` | Agent | none | Gateway base URL, normally `http://localhost:5227` in development |
| `FileAccess__AllowedRoots__0` | Agent | none | First filesystem root the Agent may inspect |
| `FileAccess__WritableRoots__0` | No | empty | First root that permits mutations; must be inside an allowed root |
| `Workspaces__Aliases__main__Path` | No | empty | Absolute machine-local path represented by the `main` workspace alias |
| `Workspaces__Aliases__main__Writable` | No | `false` | Allows write resolution only when the workspace is also inside `WritableRoots` |
| `AppLaunch__AllowedExecutables__0` | No | empty | First executable allowed for direct launch |
| `Security__AuthenticationEnabled` | No | `false` | Enables OAuth validation for MCP clients |
| `Security__PublicExposure` | No | `false` | Declares that the Gateway is reachable beyond the local machine |
| `Security__PublicBaseUrl` | With auth | empty | Public MCP resource URL used in OAuth metadata |
| `Security__OAuth__Authority` | With auth | empty | OIDC authority URL |
| `Security__OAuth__Audience` | With auth | empty | Expected access-token audience |
| `AgentSecurity__AuthenticationEnabled` | No | `false` | Requires a device bearer token on the SignalR hub |
| `AgentSecurity__TokenEnvironmentVariable` | No | `LOCALMCP_AGENT_TOKEN` | Name of the environment variable containing the device token |
| `LOCALMCP_AGENT_TOKEN` | With agent auth | none | Shared Agent-to-Gateway token |

The tracked Agent configuration also defines denied path segments, denied credential filenames, blocked key and certificate extensions, and size limits. Review those rules before widening access.

### Portable workspace aliases

Workspace aliases keep prompts and automation flows independent from drive letters. Configure aliases per machine, then discover and resolve them before calling existing absolute-path tools:

```json
{
  "Workspaces": {
    "Aliases": {
      "main": {
        "Path": "C:\\AgentBridgeWorkspace",
        "Writable": true,
        "Description": "Primary projects"
      }
    }
  }
}
```

A typical flow is:

1. Call `workspace_list` to discover aliases available on the target device.
2. Call `workspace_resolve` with `workspace: "main"` and `relativePath: "AgentBridge\\README.md"`.
3. Pass the returned `absolutePath` to `fs_read`, `fs_write`, Git, PowerShell, or another existing tool.

`workspace_resolve` rejects absolute input and traversal outside the selected root. Set `requireWritable: true` before mutations. Resolution does not bypass `PathPolicy`; the target operation still performs its normal read or write authorization.

## Architecture

```mermaid
flowchart LR
    Client["MCP client\nChatGPT, agent, or inspector"]

    subgraph Gateway["Gateway / control plane"]
        HTTP["Streamable HTTP MCP endpoint"]
        Auth["OAuth validation and scope policies"]
        Dispatch["Command dispatcher"]
        Hub["SignalR AgentHub"]
    end

    subgraph Agent["Windows Agent / execution plane"]
        Router["Command handler"]
        Files["PathPolicy and filesystem executor"]
        UIA["Windows UI Automation"]
        Win32["Window, screen, input, process, clipboard"]
        Shell["Bounded PowerShell 7 execution"]
    end

    Client --> HTTP --> Auth --> Dispatch --> Hub
    Hub -->|device-token channel| Router
    Router --> Files
    Router --> UIA
    Router --> Win32
    Router --> Shell
```

The Gateway does not directly touch the desktop. It validates and routes commands. The Agent is the only component that accesses the local filesystem, Windows APIs, UI Automation, processes, clipboard, and interactive desktop.

## Typical agent workflow

A reliable desktop workflow usually follows this order:

1. Call `device_list` or `device_status` to confirm the Agent is online.
2. Call `window_list` to locate the target window and capture its handle and PID.
3. Prefer `ui_find`, `ui_tree`, or `ui_get_text` to work through accessibility metadata.
4. Use `window_screenshot` or `screen_screenshot` when the app exposes incomplete UI Automation data.
5. Use coordinate input only with the expected foreground window, PID, and title guards.
6. Verify the result through UI state, text, a screenshot, or process/window status.

For long text entry, the practical path is often `clipboard_set` followed by a guarded `ui_hotkey` using `CTRL+V`.

`ui_hotkey` and `ui_press_key` accept the Windows key (`WIN`, `WINDOWS`, or `META`) alone or in a shortcut, along with system shortcuts such as `CTRL+ESC`, `ALT+TAB`, and `ALT+F4`. These shortcuts may change the foreground window or close it; obtain the current window handle before the next action. The target must be foreground when the key events are sent.

## Security model

AgentBridge exposes powerful local capabilities. Treat it as privileged automation infrastructure, not a harmless chat plugin.

- **Execution is not anonymously available.** `dev:execute` fails when client authentication is disabled.
- **Read and write are separate.** A client with `files:read` does not automatically receive mutation access.
- **Writes are root-scoped.** `WritableRoots` must sit inside `AllowedRoots`.
- **Sensitive paths are blocked.** The policy rejects configured segments, credential filenames, and key or certificate extensions.
- **PowerShell is bounded.** Scripts, output, and runtime have hard limits; process trees are terminated on timeout or cancellation.
- **PowerShell secrets are stripped.** Child processes remove environment variables whose names resemble tokens, passwords, API keys, credentials, cookies, or bearer secrets.
- **Coordinate input is guarded.** Screen actions verify the expected foreground window and can additionally check PID, title, and monitor.
- **Process termination is PID-first.** `process_kill` supports an expected-name guard against PID reuse and refuses protected Windows processes and the Agent itself.
- **Screenshots stay in memory.** Screenshot tools return PNG payloads with integrity metadata and do not create image files.

Do not run the Agent as administrator for normal use. PowerShell execution is deliberately disabled when the Agent process is elevated.

## Testing

Run the complete solution test suite:

```powershell
dotnet test .\LocalMcp.sln -c Release
```

The repository includes:

- unit tests for policies, tools, command validation, UI Automation, screenshots, input, process control, clipboard, and PowerShell;
- integration tests for Gateway authentication and the SignalR command path;
- architecture tests for project dependency boundaries.

Some tests interact with Windows APIs and therefore require Windows. A small number of explicitly gated tests open real interactive dialogs only when their environment flag is enabled.

To call tool methods directly with real Windows executors, without starting a Gateway or using HTTP/SignalR:

```powershell
dotnet test .\tests\LocalMcp.IntegrationTests --filter FullyQualifiedName~DirectToolCallTests --logger "console;verbosity=detailed"
```

These tests exercise filesystem operations in disposable temporary roots, workspace resolution, authorization, process listing, and PowerShell execution/sessions. The test dispatcher sends commands straight to `CommandHandler` in the same process. To include real window listing and screenshot capture on an interactive Windows desktop, set `$env:AGENTBRIDGE_TEST_DIRECT_DESKTOP = "1"` before running the command.

## Troubleshooting

### Agent startup fails with `FileAccess:AllowedRoots must contain at least one valid root directory`

The Agent refuses to start without an allowed filesystem root. Set at least `FileAccess__AllowedRoots__0` to a real directory.

### Desktop tools return `FORBIDDEN`

This is expected when `Security:AuthenticationEnabled=false`. Configure OAuth/OIDC and request the `dev:execute` scope. There is no anonymous execution bypass.

### Gateway or Agent reports a missing Agent token

`AgentSecurity:AuthenticationEnabled` is true, but the configured token environment variable is empty. Set `LOCALMCP_AGENT_TOKEN` to the same value in both process environments.

### PowerShell tools report that `pwsh.exe` is unavailable

Install PowerShell 7 and confirm this works in the Agent terminal:

```powershell
pwsh --version
```

Also confirm the Agent is not running elevated.

### Chrome DevTools tools do not appear or fail to connect

Confirm Node.js and `npx` are on PATH:

```powershell
node --version
npx --version
```

Then open Chrome with the target profile, visit `chrome://inspect/#remote-debugging`, enable **Allow remote debugging for this browser instance**, start the Gateway, and accept Chrome's permission prompt. Use `http://localhost:5227/healthz/chrome-devtools` for a structured status report. If AgentBridge reports that the MCP server restarted, Chrome may show the permission prompt again.

### A UI control cannot be found

Inspect the target with `ui_tree` or `ui_find`. Some Electron, Chromium, game, media, and custom-rendered interfaces expose little or no useful accessibility data. Use a screenshot and guarded coordinate input as the fallback.

### Build output is locked

Stop running Gateway and Agent processes before rebuilding their default output directories. A running .NET process can hold the generated DLLs open on Windows.

## Project layout

```text
src/
  LocalMcp.Gateway/         MCP HTTP server, authentication, policies, SignalR hub, tool schemas
  AgentBridge.Desktop/      WPF tray app, service supervisor, health overview, logs, workspaces
  LocalMcp.Agent.Windows/   Windows execution engine, UI Automation, Win32, filesystem, PowerShell
  LocalMcp.Contracts/       Commands and result contracts shared across the SignalR boundary
  LocalMcp.BuildingBlocks/  Shared errors and serialization

tests/
  LocalMcp.UnitTests/
  LocalMcp.IntegrationTests/
  LocalMcp.ArchitectureTests/
```

## Model, data, and cost behavior

AgentBridge does not embed or call an AI model. Model selection, conversation retention, provider billing, and prompt handling belong to the MCP client and its provider.

The bridge receives only the tool calls sent by that client. Local data returned by a tool, including screenshots, file contents, window metadata, and clipboard text, is sent back through the configured Gateway connection. Configure roots and permissions with the assumption that returned data may enter the client conversation.

## Contributing

Before opening a change:

```powershell
dotnet build .\LocalMcp.sln -c Release
dotnet test .\LocalMcp.sln -c Release
```

Keep tool inputs bounded, preserve structured error codes, add metadata and schema tests for public MCP changes, and avoid widening filesystem or desktop permissions silently.

## License

No license file is currently included in this repository. Until a license is added, the code is not automatically granted an open-source usage license.
