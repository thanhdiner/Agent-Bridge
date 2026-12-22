using System.Threading.RateLimiting;
using LocalMcp.Gateway.Connections;
using Microsoft.AspNetCore.RateLimiting;

namespace LocalMcp.Gateway.Security;

internal static class SharedPairingEndpoints
{
    internal const string RateLimitPolicy = "SharedPairing";

    internal static void AddSharedPairingRateLimit(this IServiceCollection services)
    {
        services.AddRateLimiter(options =>
        {
            options.RejectionStatusCode = StatusCodes.Status429TooManyRequests;
            options.AddPolicy(RateLimitPolicy, context => RateLimitPartition.GetFixedWindowLimiter(
                context.Connection.RemoteIpAddress?.ToString() ?? "unknown",
                _ => new FixedWindowRateLimiterOptions { PermitLimit = 40, Window = TimeSpan.FromMinutes(1) }));
        });
    }

    internal static void MapSharedPairingEndpoints(this WebApplication app)
    {
        var pairing = app.MapGroup("/api/pairing");
        pairing.MapPost("/start", (StartRequest request, SharedDeviceStore store) =>
        {
            var name = request.DeviceName?.Trim();
            if (name is not { Length: > 0 and <= 128 } || name.Any(char.IsControl) ||
                !SharedDeviceStore.IsValidToken(request.DeviceToken))
                return Results.BadRequest();

            var result = store.Start(name, request.DeviceToken!);
            return result is null ? Results.StatusCode(StatusCodes.Status429TooManyRequests) : Results.Ok(result);
        }).RequireRateLimiting(RateLimitPolicy).AllowAnonymous();

        pairing.MapPost("/confirm", (ConfirmRequest request, SharedDeviceStore store) =>
        {
            if (string.IsNullOrEmpty(request.DeviceId) || !SharedDeviceStore.IsValidCode(request.Code) ||
                !SharedDeviceStore.IsValidCode(request.ConfirmationCode) || !SharedDeviceStore.IsValidToken(request.DeviceToken))
                return Results.BadRequest();

            return store.Confirm(request.DeviceId, request.Code!, request.ConfirmationCode!, request.DeviceToken!)
                ? Results.NoContent() : Results.NotFound();
        }).RequireRateLimiting(RateLimitPolicy).AllowAnonymous();

        pairing.MapGet("/self", (HttpContext context, IAgentConnectionRegistry registry) =>
        {
            var deviceId = context.User.FindFirst(AgentTokenAuthHandler.DeviceClaim)!.Value;
            return Results.Ok(new { online = registry.GetConnectionId(deviceId) is not null });
        }).RequireAuthorization("AgentPolicy");

        pairing.MapDelete("/self", (HttpContext context, SharedDeviceStore store) =>
        {
            var deviceId = context.User.FindFirst(AgentTokenAuthHandler.DeviceClaim)!.Value;
            var token = AgentTokenAuthHandler.ReadBearerToken(context.Request);
            return token is not null && store.Revoke(deviceId, token) ? Results.NoContent() : Results.NotFound();
        }).RequireAuthorization("AgentPolicy");
    }

    internal sealed record StartRequest(string? DeviceName, string? DeviceToken);
    internal sealed record ConfirmRequest(string? DeviceId, string? Code, string? ConfirmationCode, string? DeviceToken);
}
