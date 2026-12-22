using System.Text.Json;
using LocalMcp.BuildingBlocks.Configuration;

namespace LocalMcp.Gateway.Mcp;

internal static class InstalledExternalMcp
{
    private const string OriginalWorkspace = @"F:\All Project\_Đang build\AgentBridge";

    internal static Launch? Resolve(string name, ExternalMcpServerOptions options, string? dataDirectory = null)
    {
        if (!options.UseInstalledProvider ||
            !(options.Command.Equals("cmd", StringComparison.OrdinalIgnoreCase) ||
              options.Command.Equals("cmd.exe", StringComparison.OrdinalIgnoreCase)) ||
            options.Args.Count < 3 || !options.Args[0].Equals("/c", StringComparison.OrdinalIgnoreCase))
            return null;

        var directory = Path.Combine(dataDirectory ?? LocalConfigurationPaths.GetApplicationDataDirectory(), "external-mcp");
        var file = Path.Combine(directory, "providers.json");
        if (!File.Exists(file))
            return null;

        try
        {
            var manifest = JsonSerializer.Deserialize<Manifest>(File.ReadAllText(file));
            if (manifest?.Servers is null || !manifest.Servers.TryGetValue(name, out var server) ||
                !IsInstalledFile(directory, server.Command))
                return null;

            var npm = options.Args.Count >= 4 && options.Args[1] == "npx" && options.Args[2] == "-y";
            var uv = options.Args[1] == "uvx";
            if (!(npm || uv) || string.IsNullOrEmpty(server.Package) ||
                (npm && !IsInstalledFile(directory, server.EntryPoint)) ||
                (uv && server.EntryPoint is not null))
                return null;

            var packageIndex = npm ? 3 : 2;
            var configuredPackage = options.Args[packageIndex];
            // A specific user-configured version still uses the original launcher.
            if (configuredPackage != server.Package && !(npm && configuredPackage == $"{server.Package}@latest"))
                return null;

            var args = options.Args.Skip(packageIndex + 1).ToList();
            var workingDirectory = options.WorkingDirectory;
            var environment = new Dictionary<string, string?>(StringComparer.OrdinalIgnoreCase);
            switch (name)
            {
                case "filesystem" when args.Count == 1 && args[0].Equals(OriginalWorkspace, StringComparison.OrdinalIgnoreCase):
                    if (!Directory.Exists(manifest.Workspace))
                        return null;
                    args[0] = manifest.Workspace!;
                    break;
                case "git-mcp":
                    if (args.Count == 2 && args[0] == "--repository" &&
                        (args[1].Equals(OriginalWorkspace, StringComparison.OrdinalIgnoreCase) ||
                         args[1].Equals(OriginalWorkspace + "-Commercial", StringComparison.OrdinalIgnoreCase)))
                        args.Clear();
                    if (Directory.Exists(manifest.GitDirectory))
                        environment["PATH"] = manifest.GitDirectory + Path.PathSeparator + Environment.GetEnvironmentVariable("PATH");
                    break;
                case "memory" when !Directory.Exists(workingDirectory):
                    workingDirectory = manifest.MemoryDirectory;
                    break;
                case "playwright" when File.Exists(manifest.Browser) &&
                    !args.Any(arg => arg is "--browser" or "--executable-path" or "--cdp-endpoint" ||
                        arg.StartsWith("--browser=", StringComparison.Ordinal) ||
                        arg.StartsWith("--executable-path=", StringComparison.Ordinal) ||
                        arg.StartsWith("--cdp-endpoint=", StringComparison.Ordinal)):
                    args.AddRange(["--executable-path", manifest.Browser!]);
                    break;
                case "puppeteer" when File.Exists(manifest.Browser) &&
                    string.IsNullOrEmpty(Environment.GetEnvironmentVariable("PUPPETEER_EXECUTABLE_PATH")):
                    environment["PUPPETEER_EXECUTABLE_PATH"] = manifest.Browser;
                    break;
            }

            if (npm)
                args.Insert(0, server.EntryPoint!);
            return new Launch(server.Command!, args, workingDirectory, environment);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or JsonException or ArgumentException)
        {
            return null;
        }
    }

    private static bool IsInstalledFile(string root, string? path) =>
        Path.IsPathFullyQualified(path ?? "") &&
        Path.GetFullPath(path!).StartsWith(root + Path.DirectorySeparatorChar, StringComparison.OrdinalIgnoreCase) &&
        File.Exists(path);

    internal sealed record Launch(
        string Command,
        List<string> Args,
        string? WorkingDirectory,
        Dictionary<string, string?> EnvironmentVariables);

    private sealed record Manifest(
        Dictionary<string, Provider>? Servers,
        string? Browser,
        string? GitDirectory,
        string? Workspace,
        string? MemoryDirectory);

    private sealed record Provider(string? Package, string? Command, string? EntryPoint);
}
