using System.Net;
using System.Text.Json;
using LocalMcp.Gateway.Security;
using Yarp.ReverseProxy.Forwarder;

namespace LocalMcp.Gateway.Mcp;

internal static class LegacyGatewayForwarding
{
    private static readonly HashSet<string> Paths = new(StringComparer.OrdinalIgnoreCase)
    {
        "/mcp/a", "/mcp/b", "/mcp/android/a",
        "/.well-known/oauth-protected-resource/mcp/a",
        "/.well-known/oauth-protected-resource/mcp/b",
        "/.well-known/oauth-protected-resource/mcp/android/a"
    };

    internal static async Task UseLegacyGatewayForwardingAsync(
        this WebApplication app, string address, SecurityOptions security)
    {
        if (!Uri.TryCreate(address, UriKind.Absolute, out var destination) ||
            !destination.IsLoopback || destination.Scheme != Uri.UriSchemeHttp ||
            destination.AbsolutePath != "/" || destination.Query.Length != 0 ||
            destination.Fragment.Length != 0 || destination.UserInfo.Length != 0)
            throw new InvalidOperationException("SharedGateway:LegacyGatewayUrl must be a loopback HTTP address.");

        // Standalone gateways may accept tokens from every audience in their tenant.
        // Standalone and shared tokens must be issued by separate tenants when sharing ingress.
        using var probe = new HttpClient(new SocketsHttpHandler { UseProxy = false, AllowAutoRedirect = false })
        {
            Timeout = TimeSpan.FromSeconds(5)
        };
        using var response = await probe.GetAsync(
            new Uri(destination, "/.well-known/oauth-protected-resource/mcp/a"));
        response.EnsureSuccessStatusCode();
        foreach (var path in new[] { "/mcp/a", "/mcp/b" })
        {
            using var challenge = await probe.GetAsync(new Uri(destination, path));
            if (challenge.StatusCode != HttpStatusCode.Unauthorized ||
                !challenge.Headers.WwwAuthenticate.Any(value => value.Scheme.Equals("Bearer", StringComparison.OrdinalIgnoreCase)))
                throw new InvalidOperationException("Standalone A and B must require OAuth before they can be forwarded.");
        }
        using var combinedChallenge = await probe.GetAsync(new Uri(destination, McpShardRuntime.CombinedEndpoint));
        var forwardCombined = combinedChallenge.StatusCode == HttpStatusCode.Unauthorized &&
            combinedChallenge.Headers.WwwAuthenticate.Any(value => value.Scheme.Equals("Bearer", StringComparison.OrdinalIgnoreCase));
        using var metadata = JsonDocument.Parse(await response.Content.ReadAsStreamAsync());
        var issuers = metadata.RootElement.GetProperty("authorization_servers").EnumerateArray()
            .Select(issuer => issuer.GetString()).ToArray();
        if (issuers.Length != 1 ||
            !Uri.TryCreate(issuers[0], UriKind.Absolute, out var legacyIssuer) ||
            legacyIssuer.Scheme != Uri.UriSchemeHttps ||
            string.Equals(legacyIssuer.GetLeftPart(UriPartial.Authority),
                new Uri(security.OAuth.Authority).GetLeftPart(UriPartial.Authority),
                StringComparison.OrdinalIgnoreCase))
            throw new InvalidOperationException("Standalone and shared gateways must use distinct OAuth issuers on the same public domain.");

        var forwarder = app.Services.GetRequiredService<IHttpForwarder>();
        var invoker = app.Services.GetRequiredService<LegacyGatewayHttpClient>().Invoker;
        var config = new ForwarderRequestConfig { ActivityTimeout = TimeSpan.FromMinutes(20) };
        var prefix = destination.GetLeftPart(UriPartial.Authority);
        app.Use(async (context, next) =>
        {
            var path = context.Request.Path.Value ?? string.Empty;
            if (Paths.Contains(path) || (forwardCombined &&
                (path.Equals(McpShardRuntime.CombinedEndpoint, StringComparison.OrdinalIgnoreCase) ||
                 path.Equals("/.well-known/oauth-protected-resource" + McpShardRuntime.CombinedEndpoint, StringComparison.OrdinalIgnoreCase))))
                await forwarder.SendAsync(context, prefix, invoker, config, HttpTransformer.Default);
            else
                await next(context);
        });
    }

    internal sealed class LegacyGatewayHttpClient : IDisposable
    {
        internal HttpMessageInvoker Invoker { get; } = new(new SocketsHttpHandler
        {
            UseProxy = false,
            UseCookies = false,
            AllowAutoRedirect = false,
            ConnectTimeout = TimeSpan.FromSeconds(5)
        });

        public void Dispose() => Invoker.Dispose();
    }
}
