using System.ComponentModel;
using LocalMcp.Gateway.Connections;
using LocalMcp.Gateway.Security;
using Microsoft.AspNetCore.Authorization;
using ModelContextProtocol.Protocol;
using ModelContextProtocol.Server;

namespace LocalMcp.Gateway.Mcp;

public sealed class SharedDeviceTools(
    SharedDeviceStore store,
    IAgentConnectionRegistry registry,
    IHttpContextAccessor httpContext,
    IAuthorizationService authorization)
{
    [McpServerTool(Name = "device_pair", ReadOnly = false, Destructive = false, Idempotent = true, OpenWorld = false)]
    [Description("Claims the pairing code displayed by AgentBridge Desktop for the signed-in account. Give the returned confirmation code to the user to enter in AgentBridge Desktop. Wait for the user to explicitly request pairing.")]
    public async Task<CallToolResult> PairAsync(
        [Description("The 16-character pairing code shown on the user's AgentBridge Desktop")] string code)
    {
        var owner = await GetOwnerAsync();
        if (owner is null)
            return Error("FORBIDDEN", "A signed-in account with dev:execute permission is required.");

        code = code.Trim();
        var confirmationCode = SharedDeviceStore.IsValidCode(code) ? store.Claim(owner, code) : null;
        return confirmationCode is null
            ? Error("PAIRING_UNAVAILABLE", "The code is unavailable. Generate a fresh code on the Windows device and check the account's device limit.")
            : Result($"Enter this confirmation code in AgentBridge Desktop: {confirmationCode}");
    }

    [McpServerTool(Name = "device_list", ReadOnly = true, Destructive = false, Idempotent = true, OpenWorld = false)]
    [Description("Lists the Windows devices paired to the signed-in account, with their name, device ID, online status and default selection.")]
    public async Task<CallToolResult> ListAsync()
    {
        var owner = await GetOwnerAsync();
        if (owner is null)
            return Error("FORBIDDEN", "A signed-in account with dev:execute permission is required.");

        var preferred = store.GetPreferred(owner);
        var devices = store.List(owner).Select(device => new
        {
            deviceId = device.DeviceId,
            name = device.DeviceName,
            online = registry.GetConnectionId(device.DeviceId) is not null,
            isDefault = device.DeviceId == preferred
        });
        return Result(System.Text.Json.JsonSerializer.Serialize(devices));
    }

    [McpServerTool(Name = "device_set_default", ReadOnly = false, Destructive = false, Idempotent = true, OpenWorld = false)]
    [Description("Sets which of the signed-in account's Windows devices is selected when a tool call omits deviceId.")]
    public async Task<CallToolResult> SetDefaultAsync(
        [Description("The specific paired device ID returned by device_list")] string pairedDeviceId)
    {
        var owner = await GetOwnerAsync();
        if (owner is null)
            return Error("FORBIDDEN", "A signed-in account with dev:execute permission is required.");

        return store.SetPreferred(owner, pairedDeviceId)
            ? Result("Default Windows device updated.")
            : Error("DEVICE_NOT_FOUND", "No device with that ID is paired to this account.");
    }

    [McpServerTool(Name = "device_unpair", ReadOnly = false, Destructive = true, Idempotent = true, OpenWorld = false)]
    [Description("Revokes a paired Windows device and its credential. Pair again on that device to restore access.")]
    public async Task<CallToolResult> UnpairAsync(
        [Description("The specific paired device ID returned by device_list")] string pairedDeviceId)
    {
        var owner = await GetOwnerAsync();
        if (owner is null)
            return Error("FORBIDDEN", "A signed-in account with dev:execute permission is required.");

        return store.Revoke(owner, pairedDeviceId)
            ? Result("Windows device unpaired.")
            : Error("DEVICE_NOT_FOUND", "No device with that ID is paired to this account.");
    }

    private async Task<SharedDeviceStore.DeviceOwner?> GetOwnerAsync()
    {
        var user = httpContext.HttpContext?.User;
        var owner = SharedDeviceStore.GetOwner(user);
        return owner is not null && (await authorization.AuthorizeAsync(user!, "DevExecutePolicy")).Succeeded
            ? owner
            : null;
    }

    private static CallToolResult Result(string message) => new()
    {
        Content = [new TextContentBlock { Text = message }]
    };

    private static CallToolResult Error(string code, string message) => new()
    {
        IsError = true,
        Content = [new TextContentBlock { Text = $"Error [{code}]: {message}" }]
    };
}
