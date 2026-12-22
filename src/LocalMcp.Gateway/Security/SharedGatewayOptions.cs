namespace LocalMcp.Gateway.Security;

public sealed class SharedGatewayOptions
{
    public const string SectionName = "SharedGateway";

    public bool Enabled { get; set; }
    public string DeviceStorePath { get; set; } = string.Empty;
    public string? LegacyGatewayUrl { get; set; }
}
