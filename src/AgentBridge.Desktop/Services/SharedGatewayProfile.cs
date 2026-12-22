using System;
using System.IO;
using System.Net.Http;
using System.Net.Http.Headers;
using System.Security.Cryptography;
using System.Text.Json;
using LocalMcp.BuildingBlocks.Configuration;

namespace AgentBridge.Desktop.Services;

internal sealed record SharedGatewayProfile(string GatewayUrl, string? DeviceId = null, string? DeviceToken = null)
{
    private static readonly string ProfilePath =
        Path.Combine(LocalConfigurationPaths.GetApplicationDataDirectory(), "shared-gateway.dat");

    internal static SharedGatewayProfile? Load()
    {
        if (File.Exists(ProfilePath))
        {
            var plain = ProtectedData.Unprotect(File.ReadAllBytes(ProfilePath), null, DataProtectionScope.CurrentUser);
            try
            {
                return JsonSerializer.Deserialize<SharedGatewayProfile>(plain)
                    ?? throw new InvalidDataException("Shared Gateway profile is empty.");
            }
            finally
            {
                CryptographicOperations.ZeroMemory(plain);
            }
        }

        var address = Environment.GetEnvironmentVariable("AGENTBRIDGE_SHARED_GATEWAY_URL");
        var bundledAddress = Path.Combine(AppContext.BaseDirectory, "shared-gateway-url.txt");
        if (string.IsNullOrWhiteSpace(address) && File.Exists(bundledAddress))
            address = File.ReadAllText(bundledAddress);

        return string.IsNullOrWhiteSpace(address) ? null : new SharedGatewayProfile(NormalizeAddress(address));
    }

    internal void Save()
    {
        Directory.CreateDirectory(Path.GetDirectoryName(ProfilePath)!);
        var plain = JsonSerializer.SerializeToUtf8Bytes(this);
        var temporaryPath = ProfilePath + "." + Guid.NewGuid().ToString("N") + ".tmp";
        try
        {
            var bytes = ProtectedData.Protect(plain, null, DataProtectionScope.CurrentUser);
            File.WriteAllBytes(temporaryPath, bytes);
            File.Move(temporaryPath, ProfilePath, overwrite: true);
        }
        finally
        {
            CryptographicOperations.ZeroMemory(plain);
            File.Delete(temporaryPath);
        }
    }

    internal static string NormalizeAddress(string address)
    {
        if (!Uri.TryCreate(address.Trim(), UriKind.Absolute, out var uri) ||
            (uri.Scheme != Uri.UriSchemeHttps && !(uri.IsLoopback && uri.Scheme == Uri.UriSchemeHttp)) ||
            uri.AbsolutePath != "/" || uri.UserInfo.Length > 0 || uri.Query.Length > 0 || uri.Fragment.Length > 0)
            throw new ArgumentException("Enter the Gateway HTTPS address, for example https://bridge.example.com.");

        return uri.GetLeftPart(UriPartial.Authority);
    }

    internal HttpRequestMessage CreateDeviceRequest(HttpMethod method)
    {
        var request = new HttpRequestMessage(method, $"{GatewayUrl}/api/pairing/self?deviceId={Uri.EscapeDataString(DeviceId!)}");
        request.Headers.Authorization = new AuthenticationHeaderValue("Bearer", DeviceToken);
        return request;
    }
}
