using System.Text.Json;
using LocalMcp.Gateway.Mcp;

namespace LocalMcp.UnitTests;

public sealed class InstalledExternalMcpTests
{
    [Fact]
    public void InstalledFilesystemUsesPortableWorkspaceAndPreservesCustomSettings()
    {
        var directory = Directory.CreateTempSubdirectory("agentbridge-installed-mcp-");
        try
        {
            var root = Directory.CreateDirectory(Path.Combine(directory.FullName, "external-mcp"));
            var workspace = Directory.CreateDirectory(Path.Combine(directory.FullName, "ExternalWorkspace"));
            var node = Path.Combine(root.FullName, "node.exe");
            var entry = Path.Combine(root.FullName, "filesystem.js");
            File.WriteAllText(node, "");
            File.WriteAllText(entry, "");
            File.WriteAllText(Path.Combine(root.FullName, "providers.json"), JsonSerializer.Serialize(new
            {
                Workspace = workspace.FullName,
                Servers = new Dictionary<string, object>
                {
                    ["filesystem"] = new { Package = "@modelcontextprotocol/server-filesystem", Command = node, EntryPoint = entry }
                }
            }));

            var options = new ExternalMcpServerOptions
            {
                Command = "cmd",
                Args = ["/c", "npx", "-y", "@modelcontextprotocol/server-filesystem", @"F:\All Project\_Đang build\AgentBridge"]
            };

            var installed = InstalledExternalMcp.Resolve("filesystem", options, directory.FullName);
            Assert.NotNull(installed);
            Assert.Equal(node, installed.Command);
            Assert.Equal([entry, workspace.FullName], installed.Args);

            options.Args[^1] = @"D:\My workspace";
            Assert.Equal([entry, @"D:\My workspace"], InstalledExternalMcp.Resolve("filesystem", options, directory.FullName)?.Args);

            options.Args[3] += "@2.0.0";
            Assert.Null(InstalledExternalMcp.Resolve("filesystem", options, directory.FullName));
            options.Args[3] = "@modelcontextprotocol/server-filesystem";
            options.UseInstalledProvider = false;
            Assert.Null(InstalledExternalMcp.Resolve("filesystem", options, directory.FullName));
        }
        finally
        {
            directory.Delete(recursive: true);
        }
    }
}
