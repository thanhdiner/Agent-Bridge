using System.Diagnostics;
using System.Security.Claims;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using LocalMcp.Agent.Windows.Commands;
using LocalMcp.BuildingBlocks.Errors;
using LocalMcp.BuildingBlocks.Serialization;
using LocalMcp.Contracts.Commands;
using LocalMcp.Contracts.Results;
using LocalMcp.Gateway.Commands;
using LocalMcp.Gateway.Mcp;
using LocalMcp.Gateway.Security;
using Microsoft.AspNetCore.Authorization;
using Microsoft.AspNetCore.Http;
using Microsoft.Extensions.Configuration;
using Microsoft.Extensions.DependencyInjection;
using ModelContextProtocol.Protocol;
using Xunit.Abstractions;

namespace LocalMcp.IntegrationTests;

/// <summary>
/// Calls the public tool methods and real Windows command handler in-process.
/// No Gateway host, HTTP transport, SignalR connection, or mocked executor is used.
/// </summary>
[Collection("Sequential")]
public sealed class DirectToolCallTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "AgentBridge_DirectTools_" + Guid.NewGuid().ToString("N"));
    private readonly ServiceProvider _services;
    private readonly DirectCommandDispatcher _dispatcher;
    private readonly HttpContextAccessor _context;
    private readonly ITestOutputHelper _output;
    private readonly FileSystemTools _files;

    public DirectToolCallTests(ITestOutputHelper output)
    {
        _output = output;
        Directory.CreateDirectory(_root);
        var configuration = new ConfigurationBuilder().AddInMemoryCollection(new Dictionary<string, string?>
        {
            ["Agent:DeviceId"] = "direct-tool-test",
            ["Agent:GatewayUrl"] = "http://127.0.0.1:1",
            ["FileAccess:AllowedRoots:0"] = _root,
            ["FileAccess:WritableRoots:0"] = _root,
            ["FileAccess:DeniedFileNames:0"] = ".env",
            ["Workspaces:Aliases:main:Path"] = _root,
            ["Workspaces:Aliases:main:Writable"] = "true"
        }).Build();

        var services = new ServiceCollection();
        services.AddLogging();
        services.AddAgentServices(configuration);
        services.AddSingleton<IAuthorizationHandler, ScopeHandler>();
        services.AddAuthorization(options =>
        {
            foreach (var (name, scope) in new[]
            {
                ("FilesReadPolicy", "files:read"),
                ("FilesWritePolicy", "files:write"),
                ("DevExecutePolicy", "dev:execute")
            })
            {
                options.AddPolicy(name, policy =>
                {
                    policy.RequireAuthenticatedUser();
                    policy.Requirements.Add(new ScopeRequirement([scope]));
                });
            }
        });
        _context = new HttpContextAccessor { HttpContext = new DefaultHttpContext() };
        SetScopes("files:read files:write dev:execute");
        services.AddSingleton<IHttpContextAccessor>(_context);
        services.AddSingleton<DirectCommandDispatcher>();
        services.AddSingleton<ICommandDispatcher>(provider => provider.GetRequiredService<DirectCommandDispatcher>());
        _services = services.BuildServiceProvider();
        _dispatcher = _services.GetRequiredService<DirectCommandDispatcher>();
        _files = Tool<FileSystemTools>();
    }

    [Fact]
    public async Task FileWriteReadPatch_UsesRealFilesAndHashGuards()
    {
        var path = Path.Combine(_root, "hello.txt");
        const string original = "Xin chào AgentBridge\nline-2\n";
        var created = await Call<WriteFileResult>("fs_write", () => _files.WriteFileAsync(null, path, original, createIfMissing: true));
        Assert.True(created.Created);
        Assert.Equal(Encoding.UTF8.GetByteCount(original), created.BytesWritten);

        var read = await Call<ReadFileResult>("fs_read", () => _files.ReadFileAsync(null, path));
        Assert.Equal(original, read.Content);
        Assert.Equal(created.Sha256, read.Sha256);
        Assert.Equal(Convert.ToHexString(SHA256.HashData(await File.ReadAllBytesAsync(path))).ToLowerInvariant(), read.Sha256);

        var patched = await Call<PatchFileResult>("fs_patch", () => _files.PatchFileAsync(null, path, read.Sha256,
            [new PatchEdit { OldText = "line-2", NewText = "updated" }]));
        Assert.Equal(1, patched.ReplacementsMade);
        Assert.Equal(read.Sha256, patched.PreviousSha256);
        Assert.Equal("Xin chào AgentBridge\nupdated\n", await File.ReadAllTextAsync(path));
    }

    [Fact]
    public async Task FileCopyMoveDelete_ChangesOnlyTemporaryFiles()
    {
        var source = Path.Combine(_root, "source.txt");
        var copy = Path.Combine(_root, "copy.txt");
        var moved = Path.Combine(_root, "moved.txt");
        await File.WriteAllTextAsync(source, "direct tool lifecycle", new UTF8Encoding(false));
        var read = await Call<ReadFileResult>("fs_read", () => _files.ReadFileAsync(null, source));
        var copied = await Call<CopyResult>("fs_copy", () => _files.CopyAsync(null, source, copy, expectedSourceSha256: read.Sha256));
        Assert.Equal(await File.ReadAllBytesAsync(source), await File.ReadAllBytesAsync(copy));
        Assert.Equal(read.Sha256, copied.Sha256);
        await Call<MoveResult>("fs_move", () => _files.MoveAsync(null, copy, moved, expectedSha256: read.Sha256));
        Assert.False(File.Exists(copy));
        Assert.Equal(read.Content, await File.ReadAllTextAsync(moved));
        await Call<DeleteResult>("fs_delete", () => _files.DeleteAsync(null, moved, expectedSha256: read.Sha256));
        Assert.False(File.Exists(moved));
        Assert.True(File.Exists(source));
    }

    [Fact]
    public async Task DirectoryCreateListTreeRemove_ReportsRealEntries()
    {
        var parent = Path.Combine(_root, "parent");
        var child = Path.Combine(parent, "child");
        await Call<CreateDirectoryResult>("fs_mkdir", () => _files.CreateDirectoryAsync(null, child, recursive: true));
        var path = Path.Combine(parent, "entry.txt");
        await File.WriteAllTextAsync(path, "entry", new UTF8Encoding(false));
        var listing = await Call<ListDirectoryResult>("fs_list", () => _files.ListDirectoryAsync(null, parent));
        Assert.Equal("child", Assert.Single(listing.Directories).Name);
        Assert.Equal("entry.txt", Assert.Single(listing.Files).Name);
        var tree = await Call<TreeResult>("fs_tree", () => _files.GetTreeAsync(null, parent));
        Assert.Contains(tree.Entries, entry => entry.Name == "entry.txt" && entry.Type == "file");
        await Call<RemoveDirectoryResult>("fs_rmdir", () => _files.RemoveDirectoryAsync(null, child));
        Assert.False(Directory.Exists(child));
        Assert.True(File.Exists(path));
    }

    [Fact]
    public async Task ReadRangeAndBatchRead_PreserveContentsAndPerFileErrors()
    {
        var path = Path.Combine(_root, "lines.txt");
        var missing = Path.Combine(_root, "missing.txt");
        await File.WriteAllTextAsync(path, "one\ntwo\nthree\nfour", new UTF8Encoding(false));
        var range = await Call<ReadRangeResult>("fs_read_range", () => _files.ReadRangeAsync(null, path, 2, 2));
        Assert.Equal("two\nthree", range.Content);
        Assert.Equal(4, range.TotalLines);
        var batch = await Call<BatchReadResult>("fs_batch_read", () => Tool<BatchReadTools>().BatchReadAsync(null, [path, missing, path]));
        Assert.Equal(new[] { path, missing, path }, batch.Items.Select(item => item.Path));
        Assert.Equal(2, batch.Succeeded);
        Assert.Equal(1, batch.Failed);
        Assert.Equal(ErrorCodes.FileNotFound, batch.Items[1].Error?.Code);
        Assert.Equal("one\ntwo\nthree\nfour", batch.Items[0].Data?.Content);
        var stat = await Call<StatResult>("fs_stat", () => _files.StatAsync(null, path));
        Assert.True(stat.Exists);
        Assert.Equal("file", stat.Type);
        Assert.Equal(range.Sha256, stat.Sha256);
    }

    [Fact]
    public async Task StaleHash_DoesNotOverwriteFile()
    {
        var path = Path.Combine(_root, "concurrent.txt");
        await File.WriteAllTextAsync(path, "original", new UTF8Encoding(false));
        var read = await Call<ReadFileResult>("fs_read", () => _files.ReadFileAsync(null, path));
        await File.WriteAllTextAsync(path, "changed by another writer", new UTF8Encoding(false));
        AssertError(await _files.WriteFileAsync(null, path, "must not overwrite", read.Sha256), ErrorCodes.FileConflict);
        Assert.Equal("changed by another writer", await File.ReadAllTextAsync(path));
        Assert.Equal(2, _dispatcher.CallCount);
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task ReadDeniedPath_ReturnsAgentPolicyError(bool deniedFileName)
    {
        var path = deniedFileName ? Path.Combine(_root, ".env") : Path.Combine(Path.GetTempPath(), "outside-direct-root.txt");
        if (deniedFileName)
            await File.WriteAllTextAsync(path, "test fixture");
        AssertError(await _files.ReadFileAsync(null, path), deniedFileName ? ErrorCodes.AccessDenied : ErrorCodes.PathOutsideAllowedRoot);
        Assert.Equal(1, _dispatcher.CallCount);
    }

    [Fact]
    public async Task WorkspaceListAndResolve_UseConfiguredAliasAndRejectTraversal()
    {
        var workspace = Tool<WorkspaceTools>();
        var list = await Call<WorkspaceListResult>("workspace_list", () => workspace.ListAsync(null));
        var main = Assert.Single(list.Workspaces);
        Assert.Equal("main", main.Alias);
        Assert.True(main.Available && main.Allowed && main.Writable);
        var path = Path.Combine(_root, "workspace.txt");
        await File.WriteAllTextAsync(path, "workspace fixture");
        var resolved = await Call<WorkspaceResolveResult>("workspace_resolve", () => workspace.ResolveAsync(null, "main", "workspace.txt", requireWritable: true));
        Assert.Equal(path, resolved.AbsolutePath);
        Assert.True(resolved.Exists && resolved.Writable);
        AssertError(await workspace.ResolveAsync(null, "main", "../escape.txt"), ErrorCodes.WorkspacePathOutsideRoot);
    }

    [Fact]
    public async Task InvalidToolArguments_AreRejectedBeforeHandlerRuns()
    {
        AssertError(await _files.ReadRangeAsync(null, Path.Combine(_root, "unused.txt"), 0, 2), ErrorCodes.InvalidRequest);
        Assert.Equal(0, _dispatcher.CallCount);
    }

    [Fact]
    public async Task MissingWriteScope_IsRejectedBeforeHandlerRuns()
    {
        SetScopes("files:read");
        var path = Path.Combine(_root, "forbidden.txt");
        AssertError(await _files.WriteFileAsync(null, path, "forbidden", createIfMissing: true), "FORBIDDEN");
        Assert.False(File.Exists(path));
        Assert.Equal(0, _dispatcher.CallCount);
    }

    [Fact]
    public async Task PowerShellExecute_ReturnsRealProcessOutput()
    {
        var result = await Call<PowerShellExecuteResult>("powershell_exec", () => _files.PowerShellExecuteAsync(null, _root, "Write-Output 'direct-tool-ok'", timeoutSeconds: 10));
        Assert.True(result.Success);
        Assert.Equal(0, result.ExitCode);
        Assert.Equal("direct-tool-ok", result.Stdout.Trim());
        Assert.False(result.TimedOut);
        Assert.Equal(_root, result.WorkingDirectory);
    }

    [Fact]
    public async Task PowerShellSession_StartAndPollShareRealSession()
    {
        var tools = Tool<PowerShellSessionTools>();
        var start = await Call<PowerShellStartResult>("powershell_start", () => tools.StartSessionAsync(null, _root, "Write-Output 'direct-session-ok'", timeoutSeconds: 10));
        var timer = Stopwatch.StartNew();
        PowerShellSessionResult status;
        do
        {
            status = await Call<PowerShellSessionResult>("powershell_status", () => tools.GetSessionStatusAsync(null, start.SessionId.ToString()));
            if (status.State != "running")
                break;
            await Task.Delay(50);
        } while (timer.Elapsed < TimeSpan.FromSeconds(15));
        Assert.Equal("completed", status.State);
        Assert.Equal(0, status.ExitCode);
        Assert.Equal("direct-session-ok", status.Stdout.Trim());
        Assert.Equal(start.SessionId, status.SessionId);
    }

    [Fact]
    public async Task ProcessList_FindsTheCurrentTestProcess()
    {
        using var current = Process.GetCurrentProcess();
        var result = await Call<ProcessListResult>("process_list", () => Tool<ProcessTools>().ListAsync(null, current.ProcessName, maxResults: 1000));
        Assert.Contains(result.Processes, process => process.ProcessId == Environment.ProcessId);
        Assert.Equal(result.Processes.Count, result.Count);
    }

    [DirectDesktopFact]
    public async Task WindowList_ReturnsActualDesktopWindows()
    {
        var result = await Call<WindowListResult>("window_list", () => Tool<UiAutomationTools>().ListWindowsAsync(null));
        Assert.NotEmpty(result.Windows);
        Assert.Equal(result.Windows.Count, result.Count);
        Assert.All(result.Windows, window => Assert.True(window.ProcessId > 0));
    }

    [DirectDesktopFact]
    public async Task ScreenScreenshot_ReturnsRealPngAndMetadata()
    {
        var response = await Tool<ScreenCaptureTools>().CaptureScreenAsync(null, maxWidth: 320, maxHeight: 240);
        Assert.False(response.IsError, string.Join("\n", response.Content.OfType<TextContentBlock>().Select(block => block.Text)));
        var metadata = JsonSerializer.Deserialize<JsonElement>(Assert.Single(response.Content.OfType<TextContentBlock>()).Text);
        Assert.InRange(metadata.GetProperty("width").GetInt32(), 1, 320);
        Assert.InRange(metadata.GetProperty("height").GetInt32(), 1, 240);
        var png = Assert.Single(response.Content.OfType<ImageContentBlock>());
        Assert.Equal("image/png", png.MimeType);
        Assert.Equal(new byte[] { 137, 80, 78, 71, 13, 10, 26, 10 }, png.DecodedData.Span[..8].ToArray());
        Assert.Equal(metadata.GetProperty("byteLength").GetInt32(), png.DecodedData.Length);
        Assert.Equal(metadata.GetProperty("sha256").GetString(), Convert.ToHexString(SHA256.HashData(png.DecodedData.Span)).ToLowerInvariant());
        _output.WriteLine("screen_screenshot: {0}x{1}, {2} bytes", metadata.GetProperty("width"), metadata.GetProperty("height"), metadata.GetProperty("byteLength"));
    }

    private T Tool<T>() where T : class => ActivatorUtilities.CreateInstance<T>(_services);

    private void SetScopes(string scopes) => _context.HttpContext!.User =
        new ClaimsPrincipal(new ClaimsIdentity([new Claim("scope", scopes)], "direct-test"));

    private async Task<T> Call<T>(string name, Func<Task<CallToolResult>> call)
    {
        var timer = Stopwatch.StartNew();
        var response = await call();
        var text = Assert.IsType<TextContentBlock>(Assert.Single(response.Content)).Text;
        Assert.False(response.IsError, text);
        var data = JsonSerializer.Deserialize<T>(text, JsonOptions.Default);
        Assert.NotNull(data);
        _output.WriteLine("{0}: OK ({1} ms)", name, timer.ElapsedMilliseconds);
        return data;
    }

    private static void AssertError(CallToolResult result, string code)
    {
        Assert.True(result.IsError);
        Assert.Contains($"[{code}]", Assert.IsType<TextContentBlock>(Assert.Single(result.Content)).Text);
    }

    public void Dispose()
    {
        _services.Dispose();
        var expectedParent = Path.GetFullPath(Path.GetTempPath()).TrimEnd(Path.DirectorySeparatorChar);
        var root = Path.GetFullPath(_root);
        if (!string.Equals(Path.GetDirectoryName(root), expectedParent, StringComparison.OrdinalIgnoreCase)
            || !Path.GetFileName(root).StartsWith("AgentBridge_DirectTools_", StringComparison.Ordinal))
            throw new InvalidOperationException("Unexpected direct-tool test cleanup path.");
        Directory.Delete(root, recursive: true);
    }

    private sealed class DirectCommandDispatcher(CommandHandler handler) : ICommandDispatcher
    {
        public int CallCount { get; private set; }

        public async Task<CommandResult<T>> SendAsync<T>(AgentCommand command, CancellationToken cancellationToken = default)
        {
            CallCount++;
            var result = await handler.HandleAsync(command with { DeviceId = "direct-tool-test" }, cancellationToken);
            Assert.Equal(command.CommandId, result.CommandId);
            return new CommandResult<T>
            {
                CommandId = result.CommandId,
                Success = result.Success,
                Error = result.Error,
                Data = result.Success ? result.Data.Deserialize<T>(JsonOptions.Default) : default
            };
        }

        public void CompleteCommand(Guid commandId, CommandResult<JsonElement> result) => throw new NotSupportedException("Direct calls have no SignalR pending commands.");
        public void CancelPendingCommandsForDevice(string deviceId) => throw new NotSupportedException("Direct calls have no device connection.");
    }
}

public sealed class DirectDesktopFactAttribute : FactAttribute
{
    public DirectDesktopFactAttribute()
    {
        if (!string.Equals(Environment.GetEnvironmentVariable("AGENTBRIDGE_TEST_DIRECT_DESKTOP"), "1", StringComparison.Ordinal))
            Skip = "Set AGENTBRIDGE_TEST_DIRECT_DESKTOP=1 to test the real interactive Windows desktop.";
    }
}
