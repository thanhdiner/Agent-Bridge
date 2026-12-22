using System.Net;
using System.Net.WebSockets;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Threading.Channels;
using Microsoft.AspNetCore.Hosting.Server;
using Microsoft.AspNetCore.Hosting.Server.Features;

namespace LocalMcp.Gateway.Mcp;

/// <summary>
/// A private loopback endpoint for Puppeteer to reuse the Gateway's approved
/// Chrome socket. Restarting the MCP process does not reconnect to Chrome.
/// </summary>
public sealed class ChromeCdpRelay(ChromeCdpClient cdp, ILogger<ChromeCdpRelay> logger) : IAsyncDisposable
{
    private readonly SemaphoreSlim _startGate = new(1, 1);
    private readonly SemaphoreSlim _clientGate = new(1, 1);
    private readonly SemaphoreSlim _admissionGate = new(1, 1);
    private volatile Action? _disconnectClient;
    private WebApplication? _app;
    private string? _endpoint;

    public async Task<IReadOnlyList<string>> PrepareArgumentsAsync(
        IReadOnlyList<string> arguments, CancellationToken cancellationToken)
    {
        if (!bool.TryParse(GetArgument(arguments, "auto-connect"), out var autoConnect) || !autoConnect ||
            GetArgument(arguments, "browser-url") is not null || GetArgument(arguments, "ws-endpoint") is not null)
            return arguments;

        var endpoint = await GetEndpointAsync(cancellationToken);
        var forwarded = new List<string>();
        for (var index = 0; index < arguments.Count; index++)
        {
            var key = ArgumentKey(arguments[index]);
            if (key is "auto-connect" or "channel" or "user-data-dir")
            {
                if (!arguments[index].Contains('=') && index + 1 < arguments.Count &&
                    !arguments[index + 1].StartsWith("--", StringComparison.Ordinal)) index++;
                continue;
            }
            forwarded.Add(arguments[index]);
        }
        forwarded.Add($"--wsEndpoint={endpoint}");
        return forwarded;
    }

    internal static string? GetArgument(IReadOnlyList<string> arguments, string name)
    {
        for (var index = 0; index < arguments.Count; index++)
        {
            if (ArgumentKey(arguments[index]) != name) continue;
            var equals = arguments[index].IndexOf('=');
            if (equals >= 0) return arguments[index][(equals + 1)..];
            if (index + 1 < arguments.Count && !arguments[index + 1].StartsWith("--", StringComparison.Ordinal))
                return arguments[index + 1];
            return "true";
        }
        return null;
    }

    private static string ArgumentKey(string argument)
    {
        if (!argument.StartsWith("--", StringComparison.Ordinal)) return "";
        var key = argument[2..].Split('=', 2)[0].Replace("-", "").ToLowerInvariant();
        return key switch
        {
            "autoconnect" => "auto-connect",
            "browserurl" => "browser-url",
            "wsendpoint" => "ws-endpoint",
            "userdatadir" => "user-data-dir",
            _ => key
        };
    }

    private async Task<string> GetEndpointAsync(CancellationToken cancellationToken)
    {
        await _startGate.WaitAsync(cancellationToken);
        try
        {
            if (_endpoint is not null) return _endpoint;
            var path = $"/devtools/browser/{Guid.NewGuid():N}";
            var builder = WebApplication.CreateSlimBuilder(new WebApplicationOptions
            {
                Args = [], ApplicationName = typeof(ChromeCdpRelay).Assembly.FullName,
                ContentRootPath = AppContext.BaseDirectory
            });
            builder.Logging.ClearProviders();
            builder.WebHost.UseKestrel(options => options.Listen(IPAddress.Loopback, 0));
            var app = builder.Build();
            app.UseWebSockets();
            app.MapGet(path, HandleClientAsync);
            try { await app.StartAsync(cancellationToken); }
            catch { await app.DisposeAsync(); throw; }
            var address = app.Services.GetRequiredService<IServer>().Features
                .Get<IServerAddressesFeature>()!.Addresses.Single();
            _endpoint = "ws" + address[4..] + path;
            _app = app;
            logger.LogInformation("Chrome CDP relay started on loopback; MCP and target tools share one browser connection.");
            return _endpoint;
        }
        finally { _startGate.Release(); }
    }

    private async Task HandleClientAsync(HttpContext context)
    {
        if (!context.WebSockets.IsWebSocketRequest || context.Request.Headers.ContainsKey("Origin") ||
            context.Connection.RemoteIpAddress is not { } remoteAddress || !IPAddress.IsLoopback(remoteAddress))
        {
            context.Response.StatusCode = StatusCodes.Status403Forbidden;
            return;
        }
        await _admissionGate.WaitAsync(context.RequestAborted);
        var holdsAdmission = true;
        var ownsClient = false;
        try
        {
            // A restarting MCP process may reconnect before its old socket closes.
            // Replace that subscriber while retaining the approved Chrome socket.
            _disconnectClient?.Invoke();
            await _clientGate.WaitAsync(context.RequestAborted);
            ownsClient = true;
            using var socket = await context.WebSockets.AcceptWebSocketAsync();
            using var clientLifetime = CancellationTokenSource.CreateLinkedTokenSource(context.RequestAborted);
            var token = clientLifetime.Token;
            var outgoing = Channel.CreateBounded<string>(new BoundedChannelOptions(1024)
            {
                SingleReader = true, FullMode = BoundedChannelFullMode.Wait
            });
            void AbortClient()
            {
                try { socket.Abort(); }
                catch (ObjectDisposedException) { }
            }
            async Task EnqueueAsync(string message)
            {
                try { await outgoing.Writer.WriteAsync(message, token); }
                catch (OperationCanceledException) when (token.IsCancellationRequested) { }
                catch (ChannelClosedException) { }
            }
            Task NotifyAsync(JsonElement message) => EnqueueAsync(message.GetRawText());
            void Disconnected() => AbortClient();
            _disconnectClient = () =>
            {
                try { clientLifetime.Cancel(); }
                catch (ObjectDisposedException) { }
                AbortClient();
            };
            _admissionGate.Release();
            holdsAdmission = false;
            cdp.NotificationReceived += NotifyAsync;
            cdp.ConnectionClosed += Disconnected;
            var writer = WriteMessagesAsync(socket, outgoing.Reader, token);
            var pending = new List<Task>();
            try
            {
                while (socket.State == WebSocketState.Open)
                {
                    var message = await ReadMessageAsync(socket, token);
                    if (message is null) break;
                    var command = JsonNode.Parse(message)?.AsObject()
                        ?? throw new InvalidDataException("Invalid CDP command.");
                    if (command["id"] is null || command["method"] is null)
                        throw new InvalidDataException("CDP command requires id and method.");
                    pending.RemoveAll(task => task.IsCompleted);
                    if (pending.Count >= 128) await Task.WhenAny(pending).WaitAsync(token);
                    pending.Add(ForwardAndQueueAsync(command, EnqueueAsync, token));
                }
            }
            catch (Exception ex) when (ex is WebSocketException or OperationCanceledException or JsonException or InvalidDataException)
            {
                logger.LogDebug(ex, "Chrome MCP relay client disconnected");
            }
            finally
            {
                cdp.NotificationReceived -= NotifyAsync;
                cdp.ConnectionClosed -= Disconnected;
                await clientLifetime.CancelAsync();
                outgoing.Writer.TryComplete();
                await Task.WhenAll(pending);
                await writer;
                if (socket.State == WebSocketState.CloseReceived)
                {
                    using var closeTimeout = new CancellationTokenSource(TimeSpan.FromSeconds(1));
                    try { await socket.CloseOutputAsync(WebSocketCloseStatus.NormalClosure, "", closeTimeout.Token); }
                    catch (WebSocketException) { }
                    catch (OperationCanceledException) { }
                }
                if (socket.State is not (WebSocketState.Closed or WebSocketState.Aborted))
                    socket.Abort();

                await cdp.ReleaseRelaySessionsAsync();
            }
        }
        finally
        {
            if (ownsClient)
            {
                _disconnectClient = null;
                _clientGate.Release();
            }
            if (holdsAdmission) _admissionGate.Release();
        }
    }

    private async Task ForwardAndQueueAsync(JsonObject command, Func<string, Task> enqueue, CancellationToken token)
    {
        var id = command["id"]!.DeepClone();
        try { await enqueue((await cdp.ForwardAsync(command, token)).ToJsonString()); }
        catch (OperationCanceledException) when (token.IsCancellationRequested) { }
        catch (Exception ex)
        {
            await enqueue(new JsonObject
            {
                ["id"] = id, ["sessionId"] = command["sessionId"]?.DeepClone(),
                ["error"] = new JsonObject { ["code"] = -32000, ["message"] = ex.Message }
            }.ToJsonString());
        }
    }

    private static async Task WriteMessagesAsync(WebSocket socket, ChannelReader<string> messages, CancellationToken token)
    {
        try
        {
            await foreach (var message in messages.ReadAllAsync(token))
                await socket.SendAsync(Encoding.UTF8.GetBytes(message), WebSocketMessageType.Text, true, token);
        }
        catch (OperationCanceledException) when (token.IsCancellationRequested) { }
        catch (WebSocketException) { socket.Abort(); }
    }

    internal static async Task<byte[]?> ReadMessageAsync(WebSocket socket, CancellationToken token)
    {
        var buffer = new byte[64 * 1024];
        using var message = new MemoryStream();
        WebSocketReceiveResult result;
        do
        {
            result = await socket.ReceiveAsync(new ArraySegment<byte>(buffer), token);
            if (result.MessageType == WebSocketMessageType.Close) return null;
            if (result.MessageType != WebSocketMessageType.Text || message.Length + result.Count > ChromeCdpClient.MaxMessageBytes)
                throw new InvalidDataException("CDP message must be text and at most 16 MB.");
            message.Write(buffer, 0, result.Count);
        } while (!result.EndOfMessage);
        return message.ToArray();
    }

    public async ValueTask DisposeAsync()
    {
        await _startGate.WaitAsync();
        try
        {
            if (_app is not null)
            {
                _disconnectClient?.Invoke();
                using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(5));
                await _app.StopAsync(timeout.Token);
                await _app.DisposeAsync();
                _app = null;
            }
        }
        finally { _startGate.Release(); }
    }
}
