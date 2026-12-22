using System.Text.Json;
using LocalMcp.Contracts.Commands;
using LocalMcp.Contracts.Results;

namespace LocalMcp.Gateway.Commands;

public interface ICommandDispatcher
{
    Task<CommandResult<TResult>> SendAsync<TResult>(
        AgentCommand command,
        CancellationToken cancellationToken = default
    );

    void CompleteCommand(Guid commandId, CommandResult<JsonElement> result);
    void CompleteCommandFromConnection(Guid commandId, CommandResult<JsonElement> result, string connectionId) =>
        CompleteCommand(commandId, result);
    void CancelPendingCommandsForDevice(string deviceId);
    void CancelPendingCommandsForConnection(string connectionId, string deviceId) =>
        CancelPendingCommandsForDevice(deviceId);
}
