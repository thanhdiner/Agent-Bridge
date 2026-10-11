using System.Collections.Concurrent;
using System.Net.WebSockets;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization;
using Microsoft.Extensions.Options;

namespace LocalMcp.Gateway.Mcp;

/// <summary>
/// Owns the browser connection shared by Chrome DevTools MCP and target tools.
/// Request cancellation stops waiting for a command, never the approved socket.
/// </summary>
public sealed class ChromeCdpClient : IAsyncDisposable
{
    internal const int MaxMessageBytes = 16 * 1024 * 1024;
    private static readonly JsonSerializerOptions WireJson = new()
    {
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull
    };
    private readonly ILogger<ChromeCdpClient> _logger;
    private readonly IOptions<ExternalMcpOptions>? _options;
    private readonly object _connectionGate = new();
    private readonly SemaphoreSlim _sendGate = new(1, 1);
    private readonly CancellationTokenSource _lifetime = new();
    private readonly ConcurrentDictionary<long, TaskCompletionSource<JsonElement>> _pending = new();
    private readonly ConcurrentDictionary<string, byte> _inspectionSessions = new();
    private readonly ConcurrentDictionary<string, string?> _relaySessions = new();
    private Task<ClientWebSocket>? _connectionTask;
    private ClientWebSocket? _socket;
    private Task? _receiveTask;
    private string? _inspectionBrowserSession;
    private long _nextId;
    private bool _disposed;

    public ChromeCdpClient(ILogger<ChromeCdpClient> logger, IOptions<ExternalMcpOptions>? options = null)
    {
        _logger = logger;
        _options = options;
    }

    internal event Func<JsonElement, Task>? NotificationReceived;
    internal event Action? ConnectionClosed;

    public async Task<JsonElement> SendAsync(
        string method,
        object? parameters = null,
        string? sessionId = null,
        CancellationToken cancellationToken = default)
    {
        var socket = await EnsureConnectedAsync(cancellationToken);
        // Isolate inspection attachments from Puppeteer's page/session tracking.
        var command = JsonSerializer.SerializeToNode(new
        {
            method,
            @params = parameters ?? new { },
            sessionId = sessionId ?? _inspectionBrowserSession
        }, WireJson)!.AsObject();
        var response = await SendCommandAsync(socket, command, cancellationToken);
        return GetResult(response);
    }

    internal async Task<JsonObject> ForwardAsync(JsonObject command, CancellationToken cancellationToken)
    {
        var originalId = command["id"]?.DeepClone()
            ?? throw new InvalidDataException("CDP command has no ID.");
        var socket = await EnsureConnectedAsync(cancellationToken);
        var response = await SendCommandAsync(socket, command, cancellationToken);
        var forwarded = JsonNode.Parse(response.GetRawText())!.AsObject();
        forwarded["id"] = originalId;
        return forwarded;
    }

    private async Task<JsonElement> SendCommandAsync(
        ClientWebSocket socket, JsonObject command, CancellationToken cancellationToken)
    {
        var id = Interlocked.Increment(ref _nextId);
        command["id"] = id;
        var completion = new TaskCompletionSource<JsonElement>(TaskCreationOptions.RunContinuationsAsynchronously);
        await _sendGate.WaitAsync(cancellationToken);
        try
        {
            cancellationToken.ThrowIfCancellationRequested();
            if (!_pending.TryAdd(id, completion)) throw new InvalidOperationException("CDP request ID collision.");
            var message = JsonSerializer.SerializeToUtf8Bytes(command);
            // ClientWebSocket aborts on canceled I/O. Only shutdown owns this token.
            await socket.SendAsync(message, WebSocketMessageType.Text, true, _lifetime.Token);
        }
        catch
        {
            _pending.TryRemove(id, out _);
            throw;
        }
        finally { _sendGate.Release(); }

        try
        {
            using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken, _lifetime.Token);
            timeout.CancelAfter(TimeSpan.FromSeconds(120));
            return await completion.Task.WaitAsync(timeout.Token);
        }
        finally { _pending.TryRemove(id, out _); }
    }

    private Task<ClientWebSocket> EnsureConnectedAsync(CancellationToken cancellationToken)
    {
        Task<ClientWebSocket> connection;
        lock (_connectionGate)
        {
            ObjectDisposedException.ThrowIf(_disposed, this);
            cancellationToken.ThrowIfCancellationRequested();
            if (_connectionTask is null || _connectionTask.IsCompleted &&
                (!_connectionTask.IsCompletedSuccessfully || _socket?.State != WebSocketState.Open))
                _connectionTask = ConnectAsync();
            connection = _connectionTask;
        }
        // The handshake can outlive the HTTP request while the user clicks Allow.
        return connection.WaitAsync(cancellationToken);
    }

    private async Task<ClientWebSocket> ConnectAsync()
    {
        if (_receiveTask is not null) await _receiveTask;
        _socket?.Dispose();
        _inspectionSessions.Clear();
        _relaySessions.Clear();
        _inspectionBrowserSession = null;

        var activePortPath = Path.Combine(GetUserDataDirectory(), "DevToolsActivePort");
        if (!File.Exists(activePortPath))
            throw new InvalidOperationException($"Chrome DevToolsActivePort was not found at {activePortPath}. Enable remote debugging in Chrome.");
        var lines = (await File.ReadAllLinesAsync(activePortPath, _lifetime.Token))
            .Select(line => line.Trim()).Where(line => line.Length > 0).ToArray();
        if (lines.Length < 2 || !int.TryParse(lines[0], out var port) || port is < 1 or > 65535 ||
            !lines[1].StartsWith("/devtools/browser/", StringComparison.Ordinal))
            throw new InvalidOperationException("Chrome DevToolsActivePort has an invalid browser endpoint.");

        var socket = new ClientWebSocket();
        socket.Options.KeepAliveInterval = TimeSpan.FromSeconds(20);
        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(_lifetime.Token);
        timeout.CancelAfter(TimeSpan.FromSeconds(120));
        try
        {
            _logger.LogInformation("Opening shared Chrome DevTools connection. Chrome may request Allow for this new connection.");
            await socket.ConnectAsync(new Uri($"ws://127.0.0.1:{port}{lines[1]}"), timeout.Token);
            _socket = socket;
            _receiveTask = ReceiveLoopAsync(socket);
            var response = await SendCommandAsync(socket,
                new JsonObject { ["method"] = "Target.attachToBrowserTarget", ["params"] = new JsonObject() }, timeout.Token);
            _inspectionBrowserSession = GetResult(response).GetProperty("sessionId").GetString()!;
            _inspectionSessions.TryAdd(_inspectionBrowserSession, 0);
            _logger.LogInformation("Shared Chrome DevTools connection established; Chrome tools will reuse it.");
            return socket;
        }
        catch
        {
            socket.Dispose();
            throw;
        }
    }

    private string GetUserDataDirectory()
    {
        var directory = Environment.GetEnvironmentVariable("AGENTBRIDGE_CHROME_USER_DATA_DIR");
        if (!string.IsNullOrWhiteSpace(directory)) return directory;
        if (_options?.Value.Servers.TryGetValue("chrome-devtools", out var server) == true)
        {
            directory = ChromeCdpRelay.GetArgument(server.Args, "user-data-dir");
            if (!string.IsNullOrWhiteSpace(directory)) return directory;
            var channel = ChromeCdpRelay.GetArgument(server.Args, "channel");
            var product = channel?.ToLowerInvariant() switch
            {
                "beta" => "Chrome Beta",
                "dev" => "Chrome Dev",
                "canary" => "Chrome SxS",
                _ => "Chrome"
            };
            return Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Google", product, "User Data");
        }
        return Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Google", "Chrome", "User Data");
    }

    private async Task ReceiveLoopAsync(ClientWebSocket socket)
    {
        Exception closed = new IOException("Chrome DevTools connection closed.");
        try
        {
            while (socket.State == WebSocketState.Open)
            {
                var message = await ChromeCdpRelay.ReadMessageAsync(socket, _lifetime.Token);
                if (message is null)
                {
                    if (!_lifetime.IsCancellationRequested)
                        _logger.LogInformation("Chrome closed the shared DevTools connection: status={CloseStatus}, reason={CloseReason}",
                            socket.CloseStatus, socket.CloseStatusDescription);
                    return;
                }
                using var document = JsonDocument.Parse(message);
                var root = document.RootElement;
                if (root.TryGetProperty("id", out var idValue) && idValue.TryGetInt64(out var id))
                {
                    if (_pending.TryRemove(id, out var completion)) completion.TrySetResult(root.Clone());
                    continue;
                }
                if (!IsInspectionEvent(root))
                {
                    RememberRelaySession(root);
                    if (NotificationReceived is { } subscribers)
                    {
                        // Keep a slow MCP reader from overflowing the relay's queue.
                        // Shutdown must still interrupt a subscriber waiting to write.
                        foreach (Func<JsonElement, Task> subscriber in subscribers.GetInvocationList())
                            await subscriber(root.Clone()).WaitAsync(_lifetime.Token);
                    }
                }
            }
        }
        catch (Exception ex)
        {
            closed = ex;
            if (!_lifetime.IsCancellationRequested) _logger.LogWarning(ex, "Shared Chrome DevTools connection ended");
        }
        finally
        {
            socket.Abort();
            foreach (var pair in _pending)
                if (_pending.TryRemove(pair.Key, out var completion)) completion.TrySetException(closed);
            ConnectionClosed?.Invoke();
        }
    }

    private bool IsInspectionEvent(JsonElement message)
    {
        var hasSession = message.TryGetProperty("sessionId", out var session) && session.ValueKind == JsonValueKind.String;
        var inspection = hasSession && _inspectionSessions.ContainsKey(session.GetString()!);
        if (message.TryGetProperty("method", out var method) && method.GetString() == "Target.attachedToTarget" &&
            message.TryGetProperty("params", out var parameters))
        {
            // Chrome emits the initial browser attachment before its response.
            var browserAttachment = !hasSession && parameters.TryGetProperty("targetInfo", out var target) &&
                target.TryGetProperty("type", out var type) && type.GetString() == "browser";
            if (inspection || browserAttachment)
            {
                _inspectionSessions.TryAdd(parameters.GetProperty("sessionId").GetString()!, 0);
                return true;
            }
        }
        return inspection;
    }

    private static JsonElement GetResult(JsonElement response)
    {
        if (response.TryGetProperty("error", out var error)) throw new InvalidOperationException(error.ToString());
        if (response.TryGetProperty("result", out var result)) return result;
        throw new InvalidDataException("CDP response has no result.");
    }

    private void RememberRelaySession(JsonElement message)
    {
        if (!message.TryGetProperty("method", out var method) ||
            !message.TryGetProperty("params", out var parameters) ||
            !parameters.TryGetProperty("sessionId", out var session)) return;
        if (method.GetString() == "Target.attachedToTarget")
            _relaySessions[session.GetString()!] = message.TryGetProperty("sessionId", out var parent) ? parent.GetString() : null;
        else if (method.GetString() == "Target.detachedFromTarget")
            _relaySessions.TryRemove(session.GetString()!, out _);
    }

    internal async Task ReleaseRelaySessionsAsync()
    {
        // Do not reconnect during cleanup: only a new tool call can initiate consent.
        var socket = _socket;
        if (socket?.State != WebSocketState.Open || _connectionTask?.IsCompletedSuccessfully != true) return;
        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(_lifetime.Token);
        timeout.CancelAfter(TimeSpan.FromSeconds(5));
        try
        {
            await SendCommandAsync(socket, new JsonObject
            {
                ["method"] = "Target.setAutoAttach",
                ["params"] = new JsonObject { ["autoAttach"] = false, ["waitForDebuggerOnStart"] = false, ["flatten"] = true }
            }, timeout.Token);
            foreach (var session in _relaySessions.ToArray())
                await SendCommandAsync(socket, new JsonObject
                {
                    ["method"] = "Target.detachFromTarget", ["sessionId"] = session.Value,
                    ["params"] = new JsonObject { ["sessionId"] = session.Key }
                }, timeout.Token);
            await SendCommandAsync(socket, new JsonObject
            {
                ["method"] = "Target.setDiscoverTargets", ["params"] = new JsonObject { ["discover"] = false }
            }, timeout.Token);
        }
        catch (Exception ex) { _logger.LogDebug(ex, "Chrome MCP session cleanup interrupted"); }
        finally { _relaySessions.Clear(); }
    }

    public async ValueTask DisposeAsync()
    {
        lock (_connectionGate)
        {
            if (_disposed) return;
            _disposed = true;
            _lifetime.Cancel();
            _socket?.Dispose();
        }
        if (_connectionTask is not null)
        {
            try { await _connectionTask; }
            catch { /* Shutdown can interrupt connection or initialization. */ }
        }
        if (_receiveTask is not null) await _receiveTask;
    }
}
