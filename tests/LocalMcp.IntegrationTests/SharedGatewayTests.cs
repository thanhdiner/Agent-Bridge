using System.IdentityModel.Tokens.Jwt;
using System.Net;
using System.Net.Http.Headers;
using System.Net.Http.Json;
using System.Security.Claims;
using System.Security.Cryptography;
using System.Text.Json;
using LocalMcp.Agent.Windows.Commands;
using LocalMcp.BuildingBlocks.Serialization;
using LocalMcp.Contracts.Commands;
using LocalMcp.Gateway.Hubs;
using Microsoft.AspNetCore.Authentication.JwtBearer;
using Microsoft.AspNetCore.Builder;
using Microsoft.AspNetCore.Hosting;
using Microsoft.AspNetCore.Http.Connections;
using Microsoft.AspNetCore.Mvc.Testing;
using Microsoft.AspNetCore.SignalR.Client;
using Microsoft.Extensions.Configuration;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Hosting;
using Microsoft.IdentityModel.Protocols;
using Microsoft.IdentityModel.Protocols.OpenIdConnect;
using Microsoft.IdentityModel.Tokens;

namespace LocalMcp.IntegrationTests;

public sealed class SharedGatewayTests
{
    [Fact]
    public async Task SharedIngressForwardsLegacyMcpWithoutExposingLegacyManagement()
    {
        var builder = WebApplication.CreateSlimBuilder();
        builder.WebHost.ConfigureKestrel(server => server.Listen(IPAddress.Loopback, 0));
        await using var legacy = builder.Build();
        legacy.MapGet("/.well-known/oauth-protected-resource/mcp/a", () => new
        {
            authorization_servers = new[] { "https://legacy-auth.example/" }
        });
        legacy.MapGet("/mcp/{group}", (Microsoft.AspNetCore.Http.HttpContext context) =>
        {
            context.Response.Headers.WWWAuthenticate = "Bearer";
            context.Response.StatusCode = 401;
            return Task.CompletedTask;
        });
        legacy.MapPost("/mcp/{group}", (Microsoft.AspNetCore.Http.HttpRequest request, string group) => new
        {
            group,
            authorization = request.Headers.Authorization.ToString(),
            sessionId = request.Headers["Mcp-Session-Id"].ToString()
        });
        legacy.MapGet("/api/devices", () => "legacy-management");
        await legacy.StartAsync();

        using var state = new TemporaryState();
        await using var gateway = new SharedGatewayFactory(state.Path, legacy.Urls.Single());
        using var client = gateway.CreateClient();
        foreach (var group in new[] { "a", "b", "all" })
        {
            using var request = new HttpRequestMessage(HttpMethod.Post, "/mcp/" + group);
            request.Headers.Authorization = new AuthenticationHeaderValue("Bearer", "legacy-token");
            request.Headers.Add("Mcp-Session-Id", "legacy-session");
            using var response = await client.SendAsync(request);
            var result = await response.Content.ReadFromJsonAsync<JsonElement>();
            Assert.Equal(group, result.GetProperty("group").GetString());
            Assert.Equal("Bearer legacy-token", result.GetProperty("authorization").GetString());
            Assert.Equal("legacy-session", result.GetProperty("sessionId").GetString());
        }

        using var management = await client.GetAsync("/api/devices");
        Assert.Equal(HttpStatusCode.NotFound, management.StatusCode);
        var sharedMetadata = await client.GetFromJsonAsync<JsonElement>("/.well-known/oauth-protected-resource/mcp");
        Assert.Equal("https://agentbridge-auth.example/", sharedMetadata.GetProperty("authorization_servers")[0].GetString());
    }

    [Fact]
    public async Task TwoAccountsPairAndRouteOnlyToTheirOwnDevices()
    {
        using var state = new TemporaryState();
        await using var gateway = new SharedGatewayFactory(state.Path);
        using var client = gateway.CreateClient();
        var alice = gateway.Token("auth0|alice");
        var bob = gateway.Token("auth0|bob");

        var first = await StartPairing(client, "Alice computer");
        var firstConfirmation = await ClaimPairing(client, alice, first);
        Assert.Contains("PAIRING_UNAVAILABLE", ToolText(await CallTool(client, bob, "device_pair", new { code = first.Code })));
        Assert.Equal(HttpStatusCode.NotFound, await ConfirmPairing(client, first, firstConfirmation, new string('0', 64)));
        using (var beforeConfirmation = JsonDocument.Parse(ToolText(await CallTool(client, alice, "device_list"))))
            Assert.Empty(beforeConfirmation.RootElement.EnumerateArray());
        Assert.Equal(HttpStatusCode.NoContent, await ConfirmPairing(client, first, firstConfirmation));
        Assert.Equal(HttpStatusCode.NoContent, await ConfirmPairing(client, first, firstConfirmation)); // lost response retry

        var second = await StartPairing(client, "Bob computer");
        var secondConfirmation = await ClaimPairing(client, bob, second);
        Assert.Equal(HttpStatusCode.NoContent, await ConfirmPairing(client, second, secondConfirmation));

        await using var aliceAgent = Connect(gateway, client.BaseAddress!, first.DeviceId, first.Token);
        await using var bobAgent = Connect(gateway, client.BaseAddress!, second.DeviceId, second.Token, HttpTransportType.WebSockets);
        var aliceWorkspace = state.CreateWorkspace("Alice workspace", "Alice folder");
        var bobWorkspace = state.CreateWorkspace("Bob workspace", "Bob folder");
        await using var aliceServices = CreateAgentServices(aliceWorkspace);
        await using var bobServices = CreateAgentServices(bobWorkspace);
        RegisterDirectoryListing(aliceAgent, aliceServices.GetRequiredService<CommandHandler>());
        RegisterDirectoryListing(bobAgent, bobServices.GetRequiredService<CommandHandler>());
        await aliceAgent.StartAsync();
        await bobAgent.StartAsync();

        await using var wrongAgent = Connect(gateway, client.BaseAddress!, first.DeviceId, second.Token);
        var rejected = await Assert.ThrowsAsync<HttpRequestException>(() => wrongAgent.StartAsync());
        Assert.Equal(HttpStatusCode.Unauthorized, rejected.StatusCode);

        var list = ToolText(await CallTool(client, alice, "device_list"));
        Assert.Contains(first.DeviceId, list);
        Assert.DoesNotContain(second.DeviceId, list);
        Assert.Contains("Alice folder", ToolText(await CallTool(client, alice, "fs_list", new { path = aliceWorkspace })));
        Assert.Contains("Bob folder", ToolText(await CallTool(client, bob, "fs_list", new { path = bobWorkspace })));
        Assert.True((await CallTool(client, alice, "fs_list", new { path = bobWorkspace })).GetProperty("isError").GetBoolean());
        Assert.Contains("DEVICE_NOT_FOUND", ToolText(await CallTool(client, alice, "fs_list", new { path = bobWorkspace, deviceId = second.DeviceId })));
        Assert.Contains("DEVICE_NOT_FOUND", ToolText(await CallTool(client, bob, "device_set_default", new { pairedDeviceId = first.DeviceId })));
        Assert.Contains("DEVICE_NOT_FOUND", ToolText(await CallTool(client, bob, "device_unpair", new { pairedDeviceId = first.DeviceId })));
        Assert.Contains("unpaired", ToolText(await CallTool(client, alice, "device_unpair", new { pairedDeviceId = first.DeviceId })));
        Assert.Contains("DEVICE_NOT_FOUND", ToolText(await CallTool(client, alice, "fs_list", new { path = @"C:\", deviceId = first.DeviceId })));
        using var self = new HttpRequestMessage(HttpMethod.Get, $"/api/pairing/self?deviceId={first.DeviceId}");
        self.Headers.Authorization = new AuthenticationHeaderValue("Bearer", first.Token);
        using var selfResponse = await client.SendAsync(self);
        Assert.Equal(HttpStatusCode.Unauthorized, selfResponse.StatusCode);
    }

    [Fact]
    public async Task SharedHostRejectsWrongAudienceAndLegacyEndpointsAndPersistsEnrollment()
    {
        using var state = new TemporaryState();
        Pairing pairing;
        await using (var gateway = new SharedGatewayFactory(state.Path))
        {
            using var client = gateway.CreateClient();
            using var blocked = await SendMcp(client, gateway.Token("auth0|alice", audience: "https://some-other-api.example"),
                "tools/list", new { });
            Assert.Equal(HttpStatusCode.Unauthorized, blocked.StatusCode);
            using var anonymous = await SendMcp(client, null, "tools/list", new { });
            Assert.Equal(HttpStatusCode.Unauthorized, anonymous.StatusCode);
            using var legacyHealth = await client.GetAsync("/healthz/agent/test");
            using var legacyDevices = await client.GetAsync("/api/devices");
            using var legacyAndroid = await client.GetAsync("/mcp/android/a");
            Assert.Equal(HttpStatusCode.NotFound, legacyHealth.StatusCode);
            Assert.Equal(HttpStatusCode.NotFound, legacyDevices.StatusCode);
            Assert.Equal(HttpStatusCode.NotFound, legacyAndroid.StatusCode);

            var metadata = await client.GetFromJsonAsync<JsonElement>("/.well-known/oauth-protected-resource/mcp");
            Assert.Equal("https://agentbridge-auth.example/", metadata.GetProperty("authorization_servers")[0].GetString());

            var alice = gateway.Token("auth0|alice");
            using var tools = await SendMcp(client, alice, "tools/list", new { });
            var catalog = (await ReadMcp(tools)).GetProperty("result").GetProperty("tools").EnumerateArray()
                .Select(tool => tool.GetProperty("name").GetString()).ToArray();
            Assert.Contains("device_pair", catalog);
            Assert.Contains("fs_list", catalog);
            Assert.DoesNotContain("chrome_targets_list", catalog);
            Assert.DoesNotContain("android_device_list", catalog);

            pairing = await StartPairing(client, "Persistent computer");
            var serviceAccount = gateway.Token("test-client@clients");
            Assert.Contains("FORBIDDEN", ToolText(await CallTool(client, serviceAccount, "device_pair", new { code = pairing.Code })));
            var confirmation = await ClaimPairing(client, alice, pairing);
            Assert.Equal(HttpStatusCode.NoContent, await ConfirmPairing(client, pairing, confirmation));
            Assert.Contains("updated", ToolText(await CallTool(client, alice, "device_set_default", new { pairedDeviceId = pairing.DeviceId })));
        }

        Assert.DoesNotContain(pairing.Token, await File.ReadAllTextAsync(state.Path));
        await using var restarted = new SharedGatewayFactory(state.Path);
        using var afterRestart = restarted.CreateClient();
        var devices = ToolText(await CallTool(afterRestart, restarted.Token("auth0|alice"), "device_list"));
        Assert.Contains(pairing.DeviceId, devices);
        Assert.Contains("\"isDefault\":true", devices);
        await using var restored = Connect(restarted, afterRestart.BaseAddress!, pairing.DeviceId, pairing.Token);
        await restored.StartAsync();
        Assert.Equal(HubConnectionState.Connected, restored.State);
    }

    private static async Task<Pairing> StartPairing(HttpClient client, string name)
    {
        var token = Convert.ToHexString(RandomNumberGenerator.GetBytes(32));
        using var response = await client.PostAsJsonAsync("/api/pairing/start", new { deviceName = name, deviceToken = token });
        response.EnsureSuccessStatusCode();
        var data = await response.Content.ReadFromJsonAsync<JsonElement>();
        return new(data.GetProperty("code").GetString()!, data.GetProperty("deviceId").GetString()!, token);
    }

    private static async Task<string> ClaimPairing(HttpClient client, string accessToken, Pairing pairing)
    {
        const string prefix = "Enter this confirmation code in AgentBridge Desktop: ";
        var result = ToolText(await CallTool(client, accessToken, "device_pair", new { code = pairing.Code }));
        Assert.StartsWith(prefix, result);
        return result[prefix.Length..];
    }

    private static async Task<HttpStatusCode> ConfirmPairing(HttpClient client, Pairing pairing, string confirmation, string? token = null)
    {
        using var response = await client.PostAsJsonAsync("/api/pairing/confirm", new
        {
            pairing.DeviceId, pairing.Code, confirmationCode = confirmation, deviceToken = token ?? pairing.Token
        });
        return response.StatusCode;
    }

    private static HubConnection Connect(SharedGatewayFactory gateway, Uri server, string deviceId, string token,
        HttpTransportType transport = HttpTransportType.LongPolling) =>
        new HubConnectionBuilder()
            .WithUrl(new Uri(server, $"/hubs/agent?deviceId={deviceId}"), options =>
            {
                options.AccessTokenProvider = () => Task.FromResult<string?>(token);
                options.HttpMessageHandlerFactory = _ => gateway.Server.CreateHandler();
                options.Transports = transport;
                options.WebSocketFactory = async (context, cancellationToken) =>
                {
                    var socketClient = gateway.Server.CreateWebSocketClient();
                    socketClient.ConfigureRequest = request => request.Headers["Authorization"] = $"Bearer {token}";
                    return await socketClient.ConnectAsync(context.Uri, cancellationToken);
                };
            }).Build();

    private static ServiceProvider CreateAgentServices(string workspace)
    {
        var configuration = new ConfigurationBuilder().AddInMemoryCollection(new Dictionary<string, string?>
        {
            ["FileAccess:AllowedRoots:0"] = workspace
        }).Build();
        return new ServiceCollection().AddLogging().AddAgentServices(configuration).BuildServiceProvider();
    }

    private static void RegisterDirectoryListing(HubConnection connection, CommandHandler handler)
    {
        connection.On<JsonElement>("ReceiveCommand", async command =>
        {
            var listCommand = command.Deserialize<ListDirectoryCommand>(JsonOptions.Default)
                ?? throw new InvalidDataException("The list-directory command was empty.");
            var result = await handler.HandleAsync(listCommand, CancellationToken.None);
            await connection.InvokeAsync("SubmitResult", result);
        });
    }

    private static async Task<JsonElement> CallTool(HttpClient client, string token, string name, object? arguments = null)
    {
        using var response = await SendMcp(client, token, "tools/call", new { name, arguments = arguments ?? new { } });
        return (await ReadMcp(response)).GetProperty("result");
    }

    private static async Task<HttpResponseMessage> SendMcp(HttpClient client, string? token, string method, object parameters)
    {
        using var request = new HttpRequestMessage(HttpMethod.Post, "/mcp")
        {
            Content = JsonContent.Create(new { jsonrpc = "2.0", id = 1, method, @params = parameters })
        };
        if (token is not null)
            request.Headers.Authorization = new AuthenticationHeaderValue("Bearer", token);
        request.Headers.Add("Accept", "application/json, text/event-stream");
        request.Headers.Add("MCP-Protocol-Version", "2025-06-18");
        return await client.SendAsync(request);
    }

    private static async Task<JsonElement> ReadMcp(HttpResponseMessage response)
    {
        response.EnsureSuccessStatusCode();
        var body = await response.Content.ReadAsStringAsync();
        if (response.Content.Headers.ContentType?.MediaType == "text/event-stream")
            body = body.Split('\n').First(line => line.StartsWith("data: ", StringComparison.Ordinal))[6..];
        using var document = JsonDocument.Parse(body);
        Assert.False(document.RootElement.TryGetProperty("error", out _), body);
        return document.RootElement.Clone();
    }

    private static string ToolText(JsonElement result) => result.GetProperty("content")[0].GetProperty("text").GetString()!;

    private sealed record Pairing(string Code, string DeviceId, string Token);

    private sealed class TemporaryState : IDisposable
    {
        private readonly DirectoryInfo _directory = Directory.CreateTempSubdirectory("agentbridge-shared-");

        internal string Path => System.IO.Path.Combine(_directory.FullName, "devices.json");

        internal string CreateWorkspace(string name, string subfolder)
        {
            var workspace = _directory.CreateSubdirectory(name);
            workspace.CreateSubdirectory(subfolder);
            return workspace.FullName;
        }

        public void Dispose() => _directory.Delete(recursive: true);
    }

    private sealed class SharedGatewayFactory(string path, string? legacyUrl = null) : WebApplicationFactory<AgentHub>
    {
        private const string Issuer = "https://agentbridge-auth.example/";
        private const string Audience = "https://agentbridge-api.example";
        private readonly SymmetricSecurityKey _key = new(RandomNumberGenerator.GetBytes(32));

        protected override IHost CreateHost(IHostBuilder builder)
        {
            builder.ConfigureHostConfiguration(config => config.AddInMemoryCollection(new Dictionary<string, string?>
            {
                ["SharedGateway:Enabled"] = "true",
                ["SharedGateway:DeviceStorePath"] = path,
                ["SharedGateway:LegacyGatewayUrl"] = legacyUrl ?? "",
                ["Security:AuthenticationEnabled"] = "true",
                ["Security:PublicBaseUrl"] = "https://bridge.example",
                ["Security:OAuth:Authority"] = Issuer,
                ["Security:OAuth:Audience"] = Audience
            }));
            return base.CreateHost(builder);
        }

        protected override void ConfigureWebHost(IWebHostBuilder builder)
        {
            builder.ConfigureServices(services => services.PostConfigure<JwtBearerOptions>(
                JwtBearerDefaults.AuthenticationScheme, options =>
                {
                    var oidc = new OpenIdConnectConfiguration { Issuer = Issuer };
                    oidc.SigningKeys.Add(_key);
                    options.ConfigurationManager = new StaticConfigurationManager<OpenIdConnectConfiguration>(oidc);
                }));
        }

        internal string Token(string subject, string audience = Audience) => new JwtSecurityTokenHandler().WriteToken(
            new JwtSecurityToken(Issuer, audience,
                [new Claim("sub", subject), new Claim("scope", "files:read files:write dev:execute")],
                expires: DateTime.UtcNow.AddMinutes(5),
                signingCredentials: new SigningCredentials(_key, SecurityAlgorithms.HmacSha256)));
    }
}
