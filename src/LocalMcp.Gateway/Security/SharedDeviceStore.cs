using System.Security.Claims;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using Microsoft.Extensions.Options;

namespace LocalMcp.Gateway.Security;

public sealed class SharedDeviceStore : IDisposable
{
    private const int MaxPending = 512;
    private const int MaxDevicesPerAccount = 32;
    private readonly object _gate = new();
    private readonly string _path;
    private readonly FileStream? _storeLock;
    private readonly Dictionary<string, PendingPairing> _pending = new(StringComparer.OrdinalIgnoreCase);
    private StoredState _state = new([], []);

    public SharedDeviceStore(IOptions<SharedGatewayOptions> options)
    {
        Enabled = options.Value.Enabled;
        _path = options.Value.DeviceStorePath;
        if (!Enabled)
            return;

        if (!Path.IsPathFullyQualified(_path))
            throw new InvalidOperationException("SharedGateway:DeviceStorePath must be an absolute path.");

        Directory.CreateDirectory(Path.GetDirectoryName(_path)!);
        _storeLock = File.Open(_path + ".lock", FileMode.OpenOrCreate, FileAccess.ReadWrite, FileShare.None);
        try
        {
            if (File.Exists(_path))
                _state = JsonSerializer.Deserialize<StoredState>(File.ReadAllText(_path))
                    ?? throw new InvalidDataException("Shared device store is empty.");
        }
        catch
        {
            _storeLock.Dispose();
            throw;
        }
    }

    public bool Enabled { get; }

    public static DeviceOwner? GetOwner(ClaimsPrincipal? principal)
    {
        if (principal?.Identity?.IsAuthenticated != true || principal.FindFirstValue("gty") == "client-credentials")
            return null;

        var subject = principal.FindFirstValue("sub");
        var issuer = principal.FindFirstValue("iss");
        return subject is { Length: > 0 and <= 512 } &&
               issuer is { Length: > 0 and <= 512 } &&
               !subject.EndsWith("@clients", StringComparison.Ordinal)
            ? new DeviceOwner(issuer, subject)
            : null;
    }

    internal PairingStarted? Start(string deviceName, string token)
    {
        lock (_gate)
        {
            RemoveExpired();
            if (_pending.Count >= MaxPending)
                return null;

            string code;
            do
            {
                code = CreateCode();
            } while (_pending.ContainsKey(code));

            var deviceId = "device-" + Guid.NewGuid().ToString("N");
            var expiresAt = DateTimeOffset.UtcNow.AddMinutes(5);
            _pending.Add(code, new(deviceId, deviceName, Hash(token), expiresAt));
            return new PairingStarted(code, deviceId, expiresAt);
        }
    }

    internal string? Claim(DeviceOwner owner, string code)
    {
        lock (_gate)
        {
            RemoveExpired();
            if (!_pending.TryGetValue(code, out var pairing) ||
                (pairing.Owner is not null && pairing.Owner != owner) ||
                _state.Devices.Count(device => device.Owner == owner) >= MaxDevicesPerAccount)
                return null;

            pairing.Owner = owner;
            pairing.ConfirmationCode ??= CreateCode();
            return pairing.ConfirmationCode;
        }
    }

    internal bool Confirm(string deviceId, string code, string confirmationCode, string token)
    {
        lock (_gate)
        {
            // A retry after a successful response was lost can use the same device credential.
            if (AuthenticateDevice(deviceId, token))
                return true;

            RemoveExpired();
            if (!_pending.TryGetValue(code, out var pairing) ||
                pairing.DeviceId != deviceId ||
                pairing.Owner is null ||
                !Matches(pairing.TokenHash, token) ||
                !string.Equals(pairing.ConfirmationCode, confirmationCode, StringComparison.OrdinalIgnoreCase) ||
                _state.Devices.Count(device => device.Owner == pairing.Owner) >= MaxDevicesPerAccount)
                return false;

            Save(_state with
            {
                Devices = [.. _state.Devices, new(pairing.DeviceId, pairing.DeviceName, pairing.Owner, pairing.TokenHash)]
            });
            _pending.Remove(code);
            return true;
        }
    }

    public bool AuthenticateDevice(string deviceId, string token)
    {
        lock (_gate)
        {
            return _state.Devices.FirstOrDefault(device => device.DeviceId == deviceId) is { } device &&
                   IsValidToken(token) && Matches(device.TokenHash, token);
        }
    }

    public bool OwnsDevice(DeviceOwner owner, string deviceId)
    {
        lock (_gate)
            return _state.Devices.Any(device => device.Owner == owner && device.DeviceId == deviceId);
    }

    internal SharedDevice[] List(DeviceOwner owner)
    {
        lock (_gate)
            return _state.Devices.Where(device => device.Owner == owner).ToArray();
    }

    public string? GetPreferred(DeviceOwner owner)
    {
        lock (_gate)
            return _state.Preferences.FirstOrDefault(item => item.Owner == owner)?.DeviceId;
    }

    internal bool SetPreferred(DeviceOwner owner, string deviceId)
    {
        lock (_gate)
        {
            if (!OwnsDevice(owner, deviceId))
                return false;

            Save(_state with
            {
                Preferences = [.. _state.Preferences.Where(item => item.Owner != owner), new(owner, deviceId)]
            });
            return true;
        }
    }

    internal bool Revoke(DeviceOwner owner, string deviceId)
    {
        lock (_gate)
            return OwnsDevice(owner, deviceId) && RemoveDevice(deviceId);
    }

    internal bool Revoke(string deviceId, string token)
    {
        lock (_gate)
        {
            if (!AuthenticateDevice(deviceId, token))
                return false;

            return RemoveDevice(deviceId);
        }
    }

    private bool RemoveDevice(string deviceId)
    {
        Save(new(
            _state.Devices.Where(device => device.DeviceId != deviceId).ToArray(),
            _state.Preferences.Where(item => item.DeviceId != deviceId).ToArray()));
        return true;
    }

    internal static bool IsValidToken(string? token) =>
        token is { Length: 64 } && token.All(char.IsAsciiHexDigit);

    internal static bool IsValidCode(string? code) =>
        code is { Length: 16 } && code.All(char.IsAsciiHexDigit);

    private static string CreateCode() => Convert.ToHexString(RandomNumberGenerator.GetBytes(8));
    private static byte[] Hash(string token) => SHA256.HashData(Encoding.UTF8.GetBytes(token));
    private static bool Matches(byte[] hash, string token) => CryptographicOperations.FixedTimeEquals(hash, Hash(token));

    private void RemoveExpired()
    {
        var now = DateTimeOffset.UtcNow;
        foreach (var code in _pending.Where(item => item.Value.ExpiresAt <= now).Select(item => item.Key).ToArray())
            _pending.Remove(code);
    }

    private void Save(StoredState state)
    {
        var temporaryPath = _path + ".tmp";
        using (var output = File.Create(temporaryPath))
        {
            JsonSerializer.Serialize(output, state);
            output.Flush(flushToDisk: true);
        }

        File.Move(temporaryPath, _path, overwrite: true);
        _state = state;
    }

    public void Dispose() => _storeLock?.Dispose();

    private sealed record StoredState(SharedDevice[] Devices, DevicePreference[] Preferences);
    private sealed record DevicePreference(DeviceOwner Owner, string DeviceId);
    private sealed record PendingPairing(string DeviceId, string DeviceName, byte[] TokenHash, DateTimeOffset ExpiresAt)
    {
        public DeviceOwner? Owner { get; set; }
        public string? ConfirmationCode { get; set; }
    }

    internal sealed record SharedDevice(string DeviceId, string DeviceName, DeviceOwner Owner, byte[] TokenHash);
    internal sealed record PairingStarted(string Code, string DeviceId, DateTimeOffset ExpiresAt);
    public sealed record DeviceOwner(string Issuer, string Subject);
}
