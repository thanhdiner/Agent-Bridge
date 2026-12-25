# Shared desktop-only preset

On the Rust Shared host, create an empty file named
`<deviceId>.desktop-only` beside the active `devices.json` file. The default
directory is `%LOCALAPPDATA%\AgentBridge-Rust\SharedGateway`. Use the full
paired device ID, including the `device-` prefix. The file's presence
enables the preset. Rename it to end in `.off` to restore normal access.

This requires a Shared server built with the preset. Once installed, the
server checks the file on each catalog request and tool call. Refresh the
client's tool list after changing it. Existing input holds can still be
released. Operations already in progress are unaffected.

The pairing catalog and the owner's MCP catalog for the selected device
include only device list/status, window list/focus, screenshots, physical
mouse actions, keyboard input, UI Automation, resizing and hold management. Existing authorization
checks may further reduce that list. Calls to disabled tools are rejected
even from a cached catalog. Delegated accounts keep their existing access.
External providers may continue running locally.

See [UI Automation and clipboard](shared-ui.md) for the guarded selectors and owner-dev restrictions.

Use `mouse_move` to hover without clicking. Pass physical screen pixels `x`, `y`,
`expectedForegroundWindowHandle` and `expectedProcessId`. The pointer must hit
the target window and no mouse button may be held. Optional guards include
`monitorIndex` and `expectedWindowTitle`. For delayed submenus, capture again
after the menu opens before choosing an item.

The [optional post-action screenshot](dev-capture.md) is a parameter on eleven
tools. The preset exposes 27 tools. Omitting the parameter uses
the Windows capture preference for authorized sessions (Auto by default).
Choose Manual or specify `"autoScreenshot":"off"` for the original behavior.

With multiple devices, the owner's MCP catalog follows the automatically
selected device. The preset also applies if the sole device is offline.
Explicit native and external calls targeting a restricted device are
checked independently. Rename the marker before managing pairing or
changing the default device if the preset is active.

## Optional owner development tools

The [device-specific owner opt-in](shared-pin-antigravity.md) adds up to 23 native tools to this preset. It keeps the original delegated roles and excludes external providers. Discovery and dispatch still check the token scopes. A PIN login needs new approval for the complete development grant.

| Scope | Additional tools |
| --- | --- |
| `files:read` | `fs_read`, `fs_read_range`, `fs_batch_read`, `fs_stat`, `fs_batch_stat`, `fs_list`, `fs_tree`, `fs_search`, `fs_search_context` |
| `files:write` | `fs_write`, `fs_patch`, `fs_batch_patch`, `fs_mkdir`, `fs_delete`, `fs_rmdir`, `fs_copy`, `fs_move` |
| `dev:execute` | `file_dialog_set_path` (desktop guard), `powershell_exec`, `powershell_exec_visible`, `powershell_start`, `powershell_status`, `powershell_cancel` |
