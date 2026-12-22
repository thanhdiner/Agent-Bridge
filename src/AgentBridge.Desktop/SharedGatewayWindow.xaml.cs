using System;
using System.Net;
using System.Net.Http;
using System.Net.Http.Json;
using System.Security.Cryptography;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using AgentBridge.Desktop.Services;
using Wpf.Ui.Controls;

namespace AgentBridge.Desktop;

public partial class SharedGatewayWindow : FluentWindow
{
    private static readonly HttpClient Client = new(new HttpClientHandler { AllowAutoRedirect = false })
    {
        Timeout = TimeSpan.FromSeconds(10)
    };
    private readonly CancellationTokenSource _closing = new();
    private SharedGatewayProfile? _profile;
    private SharedGatewayProfile? _pendingProfile;

    public SharedGatewayWindow()
    {
        InitializeComponent();
        _profile = SharedGatewayProfile.Load();
        GatewayAddress.Text = _profile?.GatewayUrl ?? string.Empty;
        if (_profile?.DeviceToken is not null)
        {
            GatewayAddress.IsReadOnly = true;
            StartButton.Visibility = Visibility.Collapsed;
            DisconnectButton.Visibility = Visibility.Visible;
            StatusText.Text = "This computer is paired. Your connected AgentBridge app can find it in ChatGPT.";
        }
    }

    internal bool ProfileChanged { get; private set; }

    protected override void OnClosed(EventArgs e)
    {
        _closing.Cancel();
        _closing.Dispose();
        base.OnClosed(e);
    }

    private async void Start_Click(object sender, RoutedEventArgs e) => await RunAsync(async cancellationToken =>
    {
        _pendingProfile = null;
        PairingSteps.Visibility = Visibility.Collapsed;
        var url = SharedGatewayProfile.NormalizeAddress(GatewayAddress.Text);
        var token = Convert.ToHexString(RandomNumberGenerator.GetBytes(32));
        using var response = await Client.PostAsJsonAsync($"{url}/api/pairing/start",
            new { deviceName = Environment.MachineName, deviceToken = token }, cancellationToken);
        response.EnsureSuccessStatusCode();
        var started = await response.Content.ReadFromJsonAsync<PairingStarted>(cancellationToken)
            ?? throw new InvalidOperationException("The Gateway did not return a pairing code.");
        _pendingProfile = new SharedGatewayProfile(url, started.DeviceId, token);
        PairingCode.Text = started.Code;
        ConfirmationCode.Clear();
        PairingSteps.Visibility = Visibility.Visible;
        StatusText.Text = $"Pairing code expires at {started.ExpiresAt.LocalDateTime:t}.";
    });

    private async void Confirm_Click(object sender, RoutedEventArgs e) => await RunAsync(async cancellationToken =>
    {
        if (_pendingProfile is not { } pending)
            return;

        var confirmation = ConfirmationCode.Text.Trim();
        if (confirmation.Length != 16)
        {
            StatusText.Text = "Enter the 16-character confirmation code from ChatGPT.";
            return;
        }

        using var response = await Client.PostAsJsonAsync($"{pending.GatewayUrl}/api/pairing/confirm", new
        {
            deviceId = pending.DeviceId,
            code = PairingCode.Text,
            confirmationCode = confirmation,
            deviceToken = pending.DeviceToken
        }, cancellationToken);
        if (response.StatusCode == HttpStatusCode.NotFound)
        {
            StatusText.Text = "The confirmation code did not match or expired. Check the code in ChatGPT or generate a new pairing code.";
            return;
        }

        response.EnsureSuccessStatusCode();
        pending.Save();
        ProfileChanged = true;
        DialogResult = true;
    });

    private async void Disconnect_Click(object sender, RoutedEventArgs e) => await RunAsync(async cancellationToken =>
    {
        if (_profile is not { DeviceToken: not null } profile)
            return;

        using var request = profile.CreateDeviceRequest(HttpMethod.Delete);
        using var response = await Client.SendAsync(request, cancellationToken);
        if (response.StatusCode is not (HttpStatusCode.Unauthorized or HttpStatusCode.NotFound))
            response.EnsureSuccessStatusCode();

        new SharedGatewayProfile(profile.GatewayUrl).Save();
        ProfileChanged = true;
        DialogResult = true;
    });

    private async Task RunAsync(Func<CancellationToken, Task> operation)
    {
        var token = _closing.Token;
        StartButton.IsEnabled = ConfirmButton.IsEnabled = DisconnectButton.IsEnabled = false;
        try
        {
            await operation(token);
        }
        catch (OperationCanceledException) when (token.IsCancellationRequested)
        {
        }
        catch (Exception ex)
        {
            StatusText.Text = ex.Message;
        }
        finally
        {
            if (!token.IsCancellationRequested)
                StartButton.IsEnabled = ConfirmButton.IsEnabled = DisconnectButton.IsEnabled = true;
        }
    }

    private sealed record PairingStarted(string Code, string DeviceId, DateTimeOffset ExpiresAt);
}
