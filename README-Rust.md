# AgentBridge Rust

A native Windows control center, Windows Agent, Shared Gateway, and local MCP server in one executable.

## Install on Windows

1. Download [AgentBridge-Rust-Setup-win-x64.exe](https://github.com/thanhdiner/Agent-Bridge/releases/latest/download/AgentBridge-Rust-Setup-win-x64.exe) for Windows 10 version 2004 or later, or Windows 11 on x64.
2. Run setup. It installs for the current Windows user in `%LOCALAPPDATA%\AgentBridge-Rust\App`. `Start AgentBridge Rust when I sign in to Windows` is optional.
3. Open **AgentBridge Rust** from Start. To remove it later, use **Settings → Apps → Installed apps**. Pairing and configuration data live in `%LOCALAPPDATA%\AgentBridge-Rust`.

The installer works without a Rust SDK or .NET runtime. PowerShell tools require [PowerShell 7 for Windows](https://learn.microsoft.com/en-us/powershell/scripting/install/install-powershell-on-windows). External providers are enabled individually and can [require their own runtimes or credentials](#external-providers-in-rust-cục-bộ). The current setup executable is unsigned. Its SHA-256 is available with the asset on the [release page](https://github.com/thanhdiner/Agent-Bridge/releases/latest).

| Where you want to use AgentBridge | Setup |
|---|---|
| ChatGPT on the web | [Connect and pair a Windows device](#connect-chatgpt-and-pair-a-windows-device) |
| Codex or another MCP client on the same Windows PC | [Set up local MCP](#one-time-mcp-setup) |
| Your own HTTPS endpoint for ChatGPT | [Host a Shared Gateway](#shared-gateway-in-rust) |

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

Open **Công cụ**, choose **Rust cục bộ**, select a **Provider MCP**, and click **Bật**. The control center discovers its catalog and groups the tools under the provider name. **Dò công cụ** retries discovery for the selected provider. Use **Lưu và sao chép MCP** to save the local mode and reconnect the MCP client after changing which providers are enabled. Each local MCP connection starts its enabled providers over stdio and reuses their processes for calls.

The built-in presets are `chrome-devtools`, `playwright`, `puppeteer`, `filesystem`, `git-mcp`, `github-mcp`, `context7`, `memory`, `sequential-thinking`, and `fetch-mcp`. Providers are opt-in. The npm presets use [Node.js with npm](https://nodejs.org/en/download) on PATH and install their pinned packages under *%LOCALAPPDATA%/AgentBridge-Rust/external-mcp/packages*. The Python presets use [`uvx` from uv](https://docs.astral.sh/uv/getting-started/installation/) on PATH, and `git-mcp` also uses [Git for Windows](https://git-scm.com/install/windows). Allow time for the first discovery to finish downloading packages. Browser providers may also require a browser installation or browser approval. Set `GITHUB_PERSONAL_ACCESS_TOKEN` or `CONTEXT7_API_KEY` in the MCP client process when using the corresponding service.

For a portable Node.js runtime, put `node.exe` and its bundled `node_modules/npm` directory under *%LOCALAPPDATA%/AgentBridge-Rust/external-mcp/runtime/node*. AgentBridge uses that runtime before searching PATH. The filesystem preset needs Node.js 22.12 or a newer LTS release.

`externalMcp.enabled` is the list of provider names. `externalMcp.servers` can add a custom provider or override a preset. Each entry specifies an executable `command`, a JSON string array `args`, and optional `workingDirectory`, `inheritEnv`, `initializeTimeoutSeconds`, and `toolCallTimeoutSeconds` fields. Tools retain their provider prefix, for example `chrome-devtools.list_pages`. External processes run with the Windows user's permissions. The built-in `filesystem` preset receives only workspaces configured for writing because that provider exposes write tools. The native filesystem tools continue using the Rust workspace rules.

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

Set `gateway.externalToolAllowlist` to the full names of the external tools to share from that computer, such as `memory.search_nodes`. It defaults to an empty list for stdio-only provider access. Restart the Windows Agent after changing provider settings, then refresh the connector's tool list. Provider processes run on the paired Windows device with that Windows user's permissions and credentials. Provision credentials on each device that uses the corresponding service.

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
| UI Automation and keyboard | *ui_tree*, *ui_find*, *ui_click*, *ui_type_text*, *ui_hotkey*, *ui_focus*, *ui_get_state*, *ui_get_value*, *ui_set_value*, *ui_get_text*, *ui_toggle*, *ui_expand_collapse*, *ui_select*, *ui_range_value*, *ui_scroll*, *ui_wait*, *ui_grid_read*, *ui_grid_select* |
| Clipboard | *clipboard_get*, *clipboard_set* |

Files use UTF-8 with a 2 MiB read limit and a 512 KiB write limit. Changing an existing file requires its SHA-256. Directory junctions, symbolic links, and hard-linked files are excluded from file operations. The window screenshot is a crop of the visible desktop, so put the target window in front of overlapping windows before capturing it. UI Automation tree and find calls return bounded control metadata, and *ui_click* uses the control's Invoke pattern.

Git reads authorized file paths inside a supported local repository. Diff and show accept literal repository-relative paths. PowerShell commands require an allowed writable working directory and a non-elevated Windows Agent. Their child processes use the Windows user's OS permissions and require PowerShell 7 on the target device.

Application discovery searches Windows App Paths, system directories, and common installation locations. Set `appLaunch.aliases` to map short names to installed executable paths. Set `appLaunch.allowedExecutables` to authorize additional absolute paths for `app_launch`.

Git push uses a configured HTTPS remote and credentials already available to Git Credential Manager. Visible PowerShell runs as the desktop user. Dev session health checks use local addresses. Chrome target commands use the local `DevToolsActivePort` endpoint and Chrome's connection approval. The higher-level browser workflows use the Chrome DevTools MCP provider and honor the worker's external tool allowlist on Shared.

The cloned [.NET implementation](README.md) includes the WPF control center, Android ADB agent, PowerShell sessions, Git tools, Chrome integration, and extended desktop tools. Use the .NET Windows agent for commands beyond the native list.

## Checks

~~~powershell
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
~~~

The two connection modes follow the relevant protocol specifications. [MCP transport and tool specification](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports) and [ASP.NET Core SignalR Hub Protocol](https://github.com/dotnet/aspnetcore/blob/main/src/SignalR/docs/specs/HubProtocol.md).
