using LocalMcp.Gateway.Security;

namespace LocalMcp.Gateway.Connections;

public sealed class DefaultDeviceResolver : IDeviceResolver
{
    private readonly IAgentConnectionRegistry _registry;
    private readonly IPreferredDeviceStore _preferredDeviceStore;
    private readonly SharedDeviceStore? _sharedDevices;
    private readonly IHttpContextAccessor? _httpContext;

    public DefaultDeviceResolver(
        IAgentConnectionRegistry registry,
        IPreferredDeviceStore preferredDeviceStore,
        SharedDeviceStore? sharedDevices = null,
        IHttpContextAccessor? httpContext = null)
    {
        _registry = registry;
        _preferredDeviceStore = preferredDeviceStore;
        _sharedDevices = sharedDevices;
        _httpContext = httpContext;
    }

    public DeviceResolution Resolve(string? requestedDeviceId)
    {
        SharedDeviceStore.DeviceOwner? owner = null;
        if (_sharedDevices?.Enabled == true)
        {
            owner = SharedDeviceStore.GetOwner(_httpContext?.HttpContext?.User);
            if (owner is null)
                return DeviceResolution.Failed("FORBIDDEN", "Sign in with the account that paired this device.");
        }

        if (!string.IsNullOrWhiteSpace(requestedDeviceId) &&
            !IsDefaultDeviceAlias(requestedDeviceId))
        {
            var explicitId = requestedDeviceId.Trim();
            return owner is null || _sharedDevices!.OwnsDevice(owner, explicitId)
                ? DeviceResolution.Resolved(explicitId)
                : DeviceResolution.Failed("DEVICE_NOT_FOUND", "No device with that ID is paired to this account.");
        }

        var activeDevices = _registry
            .GetActiveDeviceInfos()
            .Where(device => string.Equals(device.Platform, "windows", StringComparison.OrdinalIgnoreCase))
            .Select(device => device.DeviceId)
            .Where(deviceId => !string.IsNullOrWhiteSpace(deviceId))
            .Where(deviceId => owner is null || _sharedDevices!.OwnsDevice(owner, deviceId))
            .OrderBy(deviceId => deviceId, StringComparer.OrdinalIgnoreCase)
            .ToArray();

        var preferredDeviceId = owner is null
            ? _preferredDeviceStore.GetPreferredDeviceId()
            : _sharedDevices!.GetPreferred(owner);
        if (!string.IsNullOrWhiteSpace(preferredDeviceId))
        {
            var preferred = preferredDeviceId.Trim();
            if (activeDevices.Contains(preferred, StringComparer.OrdinalIgnoreCase))
                return DeviceResolution.Resolved(preferred);

            if (activeDevices.Length == 1)
                return DeviceResolution.Resolved(activeDevices[0]);

            if (activeDevices.Length > 1)
            {
                return DeviceResolution.Failed(
                    "PREFERRED_DEVICE_OFFLINE",
                    "The selected default device is offline and more than one desktop agent is connected. Choose another default device before running this tool.");
            }
        }

        return activeDevices.Length switch
        {
            0 => DeviceResolution.Failed(
                "NO_ACTIVE_DEVICE",
                "No active desktop agent is connected. Open AgentBridge Desktop on this computer and try again."),
            1 => DeviceResolution.Resolved(activeDevices[0]),
            _ => DeviceResolution.Failed(
                "MULTIPLE_DEVICES_SELECT_REQUIRED",
                "More than one desktop agent is connected. Select a default device before running this tool.")
        };
    }

    private static bool IsDefaultDeviceAlias(string requestedDeviceId)
    {
        var normalized = requestedDeviceId.Trim();
        return string.Equals(normalized, "local", StringComparison.OrdinalIgnoreCase) ||
            string.Equals(normalized, "current", StringComparison.OrdinalIgnoreCase) ||
            string.Equals(normalized, "default", StringComparison.OrdinalIgnoreCase) ||
            string.Equals(normalized, "active", StringComparison.OrdinalIgnoreCase);
    }
}
