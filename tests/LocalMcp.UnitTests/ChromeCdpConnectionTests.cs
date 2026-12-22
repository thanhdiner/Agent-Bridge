using System.Net;
using System.Net.WebSockets;
using System.Text.Json;
using System.Text.Json.Nodes;
using LocalMcp.Gateway.Mcp;
using Microsoft.AspNetCore.Builder;
using Microsoft.AspNetCore.Hosting;
using Microsoft.AspNetCore.Hosting.Server;
using Microsoft.AspNetCore.Hosting.Server.Features;
using Microsoft.AspNetCore.Http;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Logging;
using Microsoft.Extensions.Logging.Abstractions;
using Microsoft.Extensions.Options;

namespace LocalMcp.UnitTests;

public sealed class ChromeCdpConnectionTests
{
    private const int NotificationBurstCount = 1200;

    [Fact]
    public async Task SwitchingToolsAndRestartingMcp_ReusesOneChromeSocket()
    {
        await using var chrome = await FakeChrome.StartAsync();
        await using var cdp = chrome.CreateClient();
        await using var relay = new ChromeCdpRelay(cdp, NullLogger<ChromeCdpRelay>.Instance);
        var arguments = await relay.PrepareArgumentsAsync(["--autoConnect"], CancellationToken.None);
        var endpoint = new Uri(arguments.Single(argument => argument.StartsWith("--wsEndpoint="))[13..]);
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(10));

        using (var mcp = new ClientWebSocket())
        {
            await mcp.ConnectAsync(endpoint, timeout.Token);
            var local = cdp.SendAsync("Target.getTargets", cancellationToken: timeout.Token);
            await SendAsync(mcp, new { id = 1, method = "Browser.getVersion", @params = new { } }, timeout.Token);
            var remote = await ReadAsync(mcp, timeout.Token);
            Assert.Equal(1, remote.GetProperty("id").GetInt32());
            Assert.Equal("Browser.getVersion", remote.GetProperty("result").GetProperty("method").GetString());
            Assert.Equal("inspection-browser", (await local).GetProperty("sessionId").GetString());

            var attach = await cdp.SendAsync("Target.attachToTarget", new { targetId = "panel", flatten = true }, cancellationToken: timeout.Token);
            await cdp.SendAsync("Runtime.evaluate", new { expression = "1" }, attach.GetProperty("sessionId").GetString(), timeout.Token);
            await SendAsync(mcp, new { id = 2, method = "Test.fail", @params = new { } }, timeout.Token);
            // Inspection attachment/console events must not leak into Puppeteer.
            var error = await ReadAsync(mcp, timeout.Token);
            Assert.Equal(2, error.GetProperty("id").GetInt32());
            Assert.Equal(-32601, error.GetProperty("error").GetProperty("code").GetInt32());
            await mcp.CloseAsync(WebSocketCloseStatus.NormalClosure, "", timeout.Token);
        }

        // A new MCP process gets a new relay socket, without opening a Chrome socket.
        using var restarted = new ClientWebSocket();
        await restarted.ConnectAsync(endpoint, timeout.Token);
        await SendAsync(restarted, new { id = 1, method = "Browser.getVersion", @params = new { } }, timeout.Token);
        Assert.Equal(1, (await ReadAsync(restarted, timeout.Token)).GetProperty("id").GetInt32());
        await cdp.SendAsync("Target.getTargets", cancellationToken: timeout.Token);
        Assert.Equal(1, chrome.ConnectionCount);
        await restarted.CloseAsync(WebSocketCloseStatus.NormalClosure, "", timeout.Token);
    }

    [Fact]
    public async Task SlowMcpReader_ReceivesNotificationBurstWithoutLosingApprovedConnection()
    {
        await using var chrome = await FakeChrome.StartAsync();
        await using var cdp = chrome.CreateClient();
        await using var relay = new ChromeCdpRelay(cdp, NullLogger<ChromeCdpRelay>.Instance);
        var arguments = await relay.PrepareArgumentsAsync(["--autoConnect"], CancellationToken.None);
        var endpoint = new Uri(arguments.Single()[13..]);
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(30));
        using var mcp = new ClientWebSocket();
        await mcp.ConnectAsync(endpoint, timeout.Token);
        await SendAsync(mcp, new { id = 1, method = "Browser.getVersion", @params = new { } }, timeout.Token);
        await ReadAsync(mcp, timeout.Token);

        await SendAsync(mcp, new { id = 2, method = "Test.flood", @params = new { } }, timeout.Token);
        await chrome.FloodStarted.Task.WaitAsync(timeout.Token);
        // Simulate a busy Puppeteer client while Chrome reports its existing tabs.
        await Task.Delay(250, timeout.Token);
        var received = 0;
        var replied = false;
        while (received < NotificationBurstCount || !replied)
        {
            var message = await ReadAsync(mcp, timeout.Token);
            if (message.TryGetProperty("id", out var id))
            {
                Assert.Equal(2, id.GetInt32());
                Assert.False(message.TryGetProperty("error", out _));
                replied = true;
            }
            else
            {
                Assert.Equal("Runtime.consoleAPICalled", message.GetProperty("method").GetString());
                Assert.Equal(received++, message.GetProperty("params").GetProperty("sequence").GetInt32());
            }
        }

        await SendAsync(mcp, new { id = 3, method = "Browser.getVersion", @params = new { } }, timeout.Token);
        Assert.Equal(3, (await ReadAsync(mcp, timeout.Token)).GetProperty("id").GetInt32());
        await cdp.SendAsync("Target.getTargets", cancellationToken: timeout.Token);
        Assert.Equal(1, chrome.ConnectionCount);
        await mcp.CloseAsync(WebSocketCloseStatus.NormalClosure, "", timeout.Token);
    }

    [Fact]
    public async Task ShutdownDuringNotificationBackpressure_DoesNotWaitForTheSubscriber()
    {
        await using var chrome = await FakeChrome.StartAsync();
        await using var cdp = chrome.CreateClient();
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(10));
        var notificationStarted = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var drain = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        cdp.NotificationReceived += _ =>
        {
            notificationStarted.TrySetResult();
            return drain.Task;
        };
        try
        {
            var waiting = cdp.SendAsync("Test.notify", cancellationToken: timeout.Token);
            await notificationStarted.Task.WaitAsync(timeout.Token);
            await cdp.DisposeAsync().AsTask().WaitAsync(timeout.Token);
            await Assert.ThrowsAnyAsync<OperationCanceledException>(() => waiting);
        }
        finally { drain.TrySetResult(); }
    }

    [Fact]
    public async Task McpReconnectBeforeOldSocketCloses_ReplacesOnlyRelaySubscriber()
    {
        await using var chrome = await FakeChrome.StartAsync();
        await using var cdp = chrome.CreateClient();
        await using var relay = new ChromeCdpRelay(cdp, NullLogger<ChromeCdpRelay>.Instance);
        var arguments = await relay.PrepareArgumentsAsync(["--autoConnect"], CancellationToken.None);
        var endpoint = new Uri(arguments.Single()[13..]);
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(10));
        using var previous = new ClientWebSocket();
        await previous.ConnectAsync(endpoint, timeout.Token);
        await SendAsync(previous, new { id = 1, method = "Browser.getVersion", @params = new { } }, timeout.Token);
        await ReadAsync(previous, timeout.Token);

        using var restarted = new ClientWebSocket();
        await restarted.ConnectAsync(endpoint, timeout.Token);
        await SendAsync(restarted, new { id = 1, method = "Browser.getVersion", @params = new { } }, timeout.Token);
        Assert.Equal(1, (await ReadAsync(restarted, timeout.Token)).GetProperty("id").GetInt32());
        await cdp.SendAsync("Target.getTargets", cancellationToken: timeout.Token);
        Assert.Equal(1, chrome.ConnectionCount);
        await restarted.CloseAsync(WebSocketCloseStatus.NormalClosure, "", timeout.Token);
    }

    [Fact]
    public async Task CanceledRequestDuringApproval_DoesNotCancelSharedHandshake()
    {
        await using var chrome = await FakeChrome.StartAsync(waitForApproval: true);
        await using var cdp = chrome.CreateClient();
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(10));
        using var request = new CancellationTokenSource();
        var first = cdp.SendAsync("Target.getTargets", cancellationToken: request.Token);
        await chrome.ConnectionRequested.Task.WaitAsync(timeout.Token);
        request.Cancel();
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => first);
        chrome.Approval.TrySetResult();
        var second = await cdp.SendAsync("Target.getTargets", cancellationToken: timeout.Token);
        Assert.Equal("Target.getTargets", second.GetProperty("method").GetString());
        Assert.Equal(1, chrome.ConnectionCount);
    }

    [Fact]
    public async Task CanceledCommand_DoesNotCloseApprovedSocket()
    {
        await using var chrome = await FakeChrome.StartAsync();
        await using var cdp = chrome.CreateClient();
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(10));
        using var request = new CancellationTokenSource();
        var waiting = cdp.SendAsync("Test.wait", cancellationToken: request.Token);
        await chrome.WaitingCommand.Task.WaitAsync(timeout.Token);
        request.Cancel();
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => waiting);
        await cdp.SendAsync("Target.getTargets", cancellationToken: timeout.Token);
        Assert.Equal(1, chrome.ConnectionCount);
    }

    [Fact]
    public async Task RealBrowserDisconnect_AllowsOneNewConnectionOnNextCall()
    {
        await using var chrome = await FakeChrome.StartAsync();
        await using var cdp = chrome.CreateClient();
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(10));
        var waiting = cdp.SendAsync("Test.wait", cancellationToken: timeout.Token);
        await chrome.WaitingCommand.Task.WaitAsync(timeout.Token);
        chrome.Socket!.Abort();
        await Assert.ThrowsAnyAsync<Exception>(() => waiting);
        await cdp.SendAsync("Target.getTargets", cancellationToken: timeout.Token);
        Assert.Equal(2, chrome.ConnectionCount);
    }

    [Theory]
    [InlineData("--autoConnect")]
    [InlineData("--auto-connect=true")]
    public async Task AutoConnectArguments_UseRelayAndPreserveUnrelatedOptions(string autoConnect)
    {
        await using var cdp = new ChromeCdpClient(NullLogger<ChromeCdpClient>.Instance);
        await using var relay = new ChromeCdpRelay(cdp, NullLogger<ChromeCdpRelay>.Instance);
        var arguments = await relay.PrepareArgumentsAsync(
            ["/c", "npx", "-y", "chrome-devtools-mcp@latest", autoConnect, "--channel=beta", "--user-data-dir", "C:/profile", "--no-usage-statistics"], CancellationToken.None);
        Assert.Equal(["/c", "npx", "-y", "chrome-devtools-mcp@latest", "--no-usage-statistics"], arguments.Take(5));
        Assert.StartsWith("--wsEndpoint=ws://127.0.0.1:", arguments.Last());
    }

    [Theory]
    [InlineData("--autoConnect=false")]
    [InlineData("--browserUrl=http://127.0.0.1:9223")]
    public async Task ExplicitConnectionOptions_ArePreserved(string argument)
    {
        await using var cdp = new ChromeCdpClient(NullLogger<ChromeCdpClient>.Instance);
        await using var relay = new ChromeCdpRelay(cdp, NullLogger<ChromeCdpRelay>.Instance);
        var arguments = new[] { argument };
        Assert.Same(arguments, await relay.PrepareArgumentsAsync(arguments, CancellationToken.None));
    }

    private static Task SendAsync(WebSocket socket, object value, CancellationToken token) =>
        socket.SendAsync(JsonSerializer.SerializeToUtf8Bytes(value), WebSocketMessageType.Text, true, token);

    private static async Task<JsonElement> ReadAsync(WebSocket socket, CancellationToken token)
    {
        var buffer = new byte[65536];
        using var message = new MemoryStream();
        WebSocketReceiveResult result;
        do
        {
            result = await socket.ReceiveAsync(new ArraySegment<byte>(buffer), token);
            if (result.MessageType == WebSocketMessageType.Close) throw new IOException("Socket closed.");
            message.Write(buffer, 0, result.Count);
        } while (!result.EndOfMessage);
        using var document = JsonDocument.Parse(message.ToArray());
        return document.RootElement.Clone();
    }

    private sealed class FakeChrome : IAsyncDisposable
    {
        private readonly string _directory = Path.Combine(Path.GetTempPath(), "AgentBridgeCdpTests", Guid.NewGuid().ToString("N"));
        private WebApplication _app = null!;
        private int _connectionCount;
        public int ConnectionCount => _connectionCount;
        public WebSocket? Socket { get; private set; }
        public TaskCompletionSource ConnectionRequested { get; } = new(TaskCreationOptions.RunContinuationsAsynchronously);
        public TaskCompletionSource Approval { get; } = new(TaskCreationOptions.RunContinuationsAsynchronously);
        public TaskCompletionSource WaitingCommand { get; } = new(TaskCreationOptions.RunContinuationsAsynchronously);
        public TaskCompletionSource FloodStarted { get; } = new(TaskCreationOptions.RunContinuationsAsynchronously);

        public static async Task<FakeChrome> StartAsync(bool waitForApproval = false)
        {
            var chrome = new FakeChrome();
            if (!waitForApproval) chrome.Approval.TrySetResult();
            var builder = WebApplication.CreateSlimBuilder(new WebApplicationOptions { Args = [] });
            builder.Logging.ClearProviders();
            builder.WebHost.UseKestrel(options => options.Listen(IPAddress.Loopback, 0));
            chrome._app = builder.Build();
            chrome._app.UseWebSockets();
            chrome._app.MapGet("/devtools/browser/test", chrome.HandleAsync);
            await chrome._app.StartAsync();
            var address = chrome._app.Services.GetRequiredService<IServer>().Features.Get<IServerAddressesFeature>()!.Addresses.Single();
            Directory.CreateDirectory(chrome._directory);
            await File.WriteAllTextAsync(Path.Combine(chrome._directory, "DevToolsActivePort"), $"{new Uri(address).Port}\n/devtools/browser/test\n");
            return chrome;
        }

        public ChromeCdpClient CreateClient() => new(NullLogger<ChromeCdpClient>.Instance,
            Options.Create(new ExternalMcpOptions
            {
                Servers = new() { ["chrome-devtools"] = new ExternalMcpServerOptions { Args = ["--autoConnect", "--user-data-dir", _directory] } }
            }));

        private async Task HandleAsync(HttpContext context)
        {
            Interlocked.Increment(ref _connectionCount);
            ConnectionRequested.TrySetResult();
            await Approval.Task.WaitAsync(context.RequestAborted);
            using var socket = await context.WebSockets.AcceptWebSocketAsync();
            Socket = socket;
            try
            {
                while (socket.State == WebSocketState.Open)
                {
                    var command = await ReadAsync(socket, context.RequestAborted);
                    var method = command.GetProperty("method").GetString();
                    var sessionId = command.TryGetProperty("sessionId", out var session) ? session.GetString() : null;
                    if (method == "Test.wait") { WaitingCommand.TrySetResult(); continue; }
                    if (method is "Test.flood" or "Test.notify")
                    {
                        FloodStarted.TrySetResult();
                        var data = new string('x', 16 * 1024);
                        var count = method == "Test.flood" ? NotificationBurstCount : 1;
                        for (var sequence = 0; sequence < count; sequence++)
                            await SendAsync(socket, new
                            {
                                method = "Runtime.consoleAPICalled",
                                @params = new { sequence, data }
                            }, context.RequestAborted);
                    }
                    object result = new { method, sessionId };
                    if (method is "Target.attachToBrowserTarget" or "Target.attachToTarget")
                    {
                        var attachedSession = method == "Target.attachToBrowserTarget" ? "inspection-browser" : "inspection-panel";
                        await SendAsync(socket, new
                        {
                            method = "Target.attachedToTarget", sessionId,
                            @params = new { sessionId = attachedSession, targetInfo = new { type = method == "Target.attachToBrowserTarget" ? "browser" : "page" } }
                        }, context.RequestAborted);
                        result = new { sessionId = attachedSession };
                    }
                    if (method == "Runtime.evaluate")
                        await SendAsync(socket, new { method = "Runtime.consoleAPICalled", sessionId, @params = new { } }, context.RequestAborted);
                    var reply = new JsonObject { ["id"] = command.GetProperty("id").GetInt64() };
                    if (sessionId is not null) reply["sessionId"] = sessionId;
                    if (method == "Test.fail") reply["error"] = new JsonObject { ["code"] = -32601, ["message"] = "Unknown method" };
                    else reply["result"] = JsonSerializer.SerializeToNode(result);
                    await SendAsync(socket, reply, context.RequestAborted);
                }
            }
            catch (Exception ex) when (ex is WebSocketException or OperationCanceledException or IOException) { }
        }

        public async ValueTask DisposeAsync()
        {
            Approval.TrySetResult();
            await _app.DisposeAsync();
            var fullDirectory = Path.GetFullPath(_directory);
            var testRoot = Path.GetFullPath(Path.Combine(Path.GetTempPath(), "AgentBridgeCdpTests")) + Path.DirectorySeparatorChar;
            if (fullDirectory.StartsWith(testRoot, StringComparison.OrdinalIgnoreCase)) Directory.Delete(fullDirectory, recursive: true);
        }
    }
}
