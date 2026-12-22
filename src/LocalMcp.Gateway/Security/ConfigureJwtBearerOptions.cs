using LocalMcp.Gateway.Mcp;
using Microsoft.AspNetCore.Authentication.JwtBearer;
using Microsoft.Extensions.Options;
using Microsoft.IdentityModel.Tokens;

namespace LocalMcp.Gateway.Security;

public sealed class ConfigureJwtBearerOptions : IConfigureNamedOptions<JwtBearerOptions>
{
    private readonly SecurityOptions _securityOptions;
    private readonly bool _sharedMode;

    public ConfigureJwtBearerOptions(IOptions<SecurityOptions> securityOptions, IOptions<SharedGatewayOptions> sharedOptions)
    {
        _securityOptions = securityOptions.Value;
        _sharedMode = sharedOptions.Value.Enabled;
    }

    public void Configure(string? name, JwtBearerOptions options)
    {
        if (name != JwtBearerDefaults.AuthenticationScheme)
        {
            return;
        }

        if (!_securityOptions.AuthenticationEnabled)
        {
            return;
        }

        options.Authority = _securityOptions.OAuth.Authority;
        options.Audience = string.IsNullOrWhiteSpace(_securityOptions.OAuth.Audience) ? null : _securityOptions.OAuth.Audience;
        if (_sharedMode)
            options.MapInboundClaims = false;

        options.TokenValidationParameters = new TokenValidationParameters
        {
            ValidateIssuer = true,
            ValidateAudience = _sharedMode,
            ValidateLifetime = true,
            ValidateIssuerSigningKey = true
        };

        // Custom challenge header builder
        var publicBaseUrl = _securityOptions.PublicBaseUrl;
        var requiredScopes = _securityOptions.OAuth.RequiredScopes;

        options.Events = new JwtBearerEvents
        {
            OnChallenge = async context =>
            {
                // Skip default ASP.NET Core challenge response
                context.HandleResponse();

                context.Response.StatusCode = StatusCodes.Status401Unauthorized;
                context.Response.ContentType = "application/json";

                var requestPath = context.Request.Path.Value ?? string.Empty;
                var isAndroid = requestPath.EndsWith("/mcp/android/a", StringComparison.OrdinalIgnoreCase);
                var isB = requestPath.EndsWith("/mcp/b", StringComparison.OrdinalIgnoreCase);
                var isA = requestPath.EndsWith("/mcp/a", StringComparison.OrdinalIgnoreCase);
                var isCombined = requestPath.TrimEnd('/').Equals(McpShardRuntime.CombinedEndpoint, StringComparison.OrdinalIgnoreCase);
                var metadataSuffix = isCombined
                    ? "/.well-known/oauth-protected-resource" + McpShardRuntime.CombinedEndpoint
                    : isAndroid
                    ? "/.well-known/oauth-protected-resource/mcp/android/a"
                    : isB
                        ? "/.well-known/oauth-protected-resource/mcp/b"
                        : isA
                            ? "/.well-known/oauth-protected-resource/mcp/a"
                            : "/.well-known/oauth-protected-resource";

                var endpointRealm = isCombined
                    ? publicBaseUrl.TrimEnd('/') + McpShardRuntime.CombinedEndpoint
                    : isAndroid
                    ? $"{publicBaseUrl.TrimEnd('/')}/mcp/android/a"
                    : isB
                        ? $"{publicBaseUrl.TrimEnd('/')}/mcp/b"
                            : $"{publicBaseUrl.TrimEnd('/')}/{(_sharedMode ? "mcp" : "mcp/a")}";
                var metadataUrl = $"{publicBaseUrl.TrimEnd('/')}{metadataSuffix}";
                var scopesStr = string.Join(" ", requiredScopes.Distinct());
                context.Response.Headers.Append("Access-Control-Allow-Origin", "*");
                context.Response.Headers.Append("WWW-Authenticate", $"Bearer realm=\"{endpointRealm}\", resource_metadata=\"{metadataUrl}\", scope=\"{scopesStr}\"");
                await context.Response.WriteAsync("{\"error\":\"unauthorized\",\"message\":\"Authentication required\"}");
            }
        };
    }

    public void Configure(JwtBearerOptions options)
    {
        Configure(JwtBearerDefaults.AuthenticationScheme, options);
    }
}
