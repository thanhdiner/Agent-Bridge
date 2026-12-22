using System;
using System.Collections.ObjectModel;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Input;
using System.Windows.Media;
using System.Windows.Threading;
using AgentBridge.Desktop.Services;
using LocalMcp.BuildingBlocks.Configuration;
using Wpf.Ui.Controls;

namespace AgentBridge.Desktop;

public partial class MainWindow : FluentWindow
{
    private readonly ServiceSupervisor _supervisor;
    private readonly UpdateService _updateService = new();
    private readonly DeviceSelectionService _deviceSelectionService = new();
    private readonly LocalWorkspaceConfigurationStore _store = new();
    private readonly ObservableCollection<WorkspaceConfigurationEntry> _workspaces = [];
    private readonly ObservableCollection<DeviceChoice> _deviceChoices = [];
    private bool _isCheckingForUpdates;
    private bool _isRefreshingDevices;
    private bool _ignoreDeviceSelection;
    private readonly DispatcherTimer _feedbackTimer = new()
    {
        Interval = TimeSpan.FromSeconds(4)
    };

    public MainWindow(ServiceSupervisor supervisor)
    {
        _supervisor = supervisor ?? throw new ArgumentNullException(nameof(supervisor));
        InitializeComponent();
        InitializeToolVisibilityUi();
        InitializeRuntimeUi();
        InitializeAndroidUi();
        WorkspaceList.ItemsSource = _workspaces;
        DefaultDeviceComboBox.ItemsSource = _deviceChoices;
        ConfigPathText.Text = _store.ConfigurationPath;
        LogsDirectoryText.Text = _supervisor.Current.LogsDirectory;
        Loaded += MainWindow_Loaded;
        Closed += MainWindow_Closed;
        _feedbackTimer.Tick += FeedbackTimer_Tick;
        _supervisor.SnapshotChanged += OnSupervisorSnapshotChanged;
        ShowOverview();
        ApplySupervisorSnapshot(_supervisor.Current);
    }

    private async void MainWindow_Loaded(object sender, RoutedEventArgs e)
    {
        Loaded -= MainWindow_Loaded;
        await ReloadAsync();
        await RefreshDeviceSelectionAsync(showErrors: false);
        await RefreshActivationStatusAsync(showErrors: false);
        _ = CheckForUpdatesAsync(isManual: false);
    }

    private void MainWindow_Closed(object? sender, EventArgs e)
    {
        _supervisor.SnapshotChanged -= OnSupervisorSnapshotChanged;
        _androidPage?.Dispose();
    }

    private static readonly System.Windows.Media.Brush ActiveNavBackground = new System.Windows.Media.SolidColorBrush(System.Windows.Media.Color.FromRgb(0xF4, 0x7C, 0x20));
    private static readonly System.Windows.Media.Brush ActiveNavForeground = System.Windows.Media.Brushes.White;
    private static readonly System.Windows.Media.Brush ActiveNavHoverBackground = new System.Windows.Media.SolidColorBrush(System.Windows.Media.Color.FromRgb(0xE0, 0x6B, 0x12));
    private static readonly System.Windows.Media.Brush InactiveNavHoverBackground = new System.Windows.Media.SolidColorBrush(System.Windows.Media.Color.FromRgb(0x24, 0x24, 0x24));
    private static readonly System.Windows.Media.Brush InactiveNavForeground = new System.Windows.Media.SolidColorBrush(System.Windows.Media.Color.FromRgb(0xD4, 0xD4, 0xD8));

    public void ApplyNavButtonStyle(Wpf.Ui.Controls.Button? button, bool isActive)
    {
        if (button is null)
            return;

        if (isActive)
        {
            button.Appearance = ControlAppearance.Primary;
            button.Background = ActiveNavBackground;
            button.Foreground = ActiveNavForeground;
            button.BorderBrush = System.Windows.Media.Brushes.Transparent;
            button.MouseOverBackground = ActiveNavHoverBackground;
        }
        else
        {
            button.Appearance = ControlAppearance.Transparent;
            button.Background = System.Windows.Media.Brushes.Transparent;
            button.Foreground = InactiveNavForeground;
            button.BorderBrush = System.Windows.Media.Brushes.Transparent;
            button.MouseOverBackground = InactiveNavHoverBackground;
        }
    }

    private void OverviewNav_Click(object sender, RoutedEventArgs e) => ShowOverview();

    private void WorkspacesNav_Click(object sender, RoutedEventArgs e) => ShowWorkspaces();

    private async void SharedGateway_Click(object sender, RoutedEventArgs e)
    {
        try
        {
            var dialog = new SharedGatewayWindow { Owner = this };
            dialog.ShowDialog();
            if (dialog.ProfileChanged)
                await _supervisor.RestartAsync();
        }
        catch (Exception ex)
        {
            System.Windows.MessageBox.Show(this, ex.Message, "Connect to ChatGPT", System.Windows.MessageBoxButton.OK, MessageBoxImage.Error);
        }
    }

    private void ShowOverview()
    {
        OverviewPage.Visibility = Visibility.Visible;
        WorkspacePage.Visibility = Visibility.Collapsed;
        if (_toolPage is not null)
            _toolPage.Visibility = Visibility.Collapsed;
        if (_runtimePage is not null)
            _runtimePage.Visibility = Visibility.Collapsed;
        if (_androidPage is not null)
            _androidPage.Visibility = Visibility.Collapsed;

        ApplyNavButtonStyle(OverviewNavButton, true);
        ApplyNavButtonStyle(WorkspacesNavButton, false);
        ApplyNavButtonStyle(_toolsNavButton, false);
        ApplyNavButtonStyle(_runtimeNavButton, false);
        ApplyNavButtonStyle(_androidNavButton, false);
    }

    private void ShowWorkspaces()
    {
        OverviewPage.Visibility = Visibility.Collapsed;
        WorkspacePage.Visibility = Visibility.Visible;
        if (_toolPage is not null)
            _toolPage.Visibility = Visibility.Collapsed;
        if (_runtimePage is not null)
            _runtimePage.Visibility = Visibility.Collapsed;
        if (_androidPage is not null)
            _androidPage.Visibility = Visibility.Collapsed;

        ApplyNavButtonStyle(OverviewNavButton, false);
        ApplyNavButtonStyle(WorkspacesNavButton, true);
        ApplyNavButtonStyle(_toolsNavButton, false);
        ApplyNavButtonStyle(_runtimeNavButton, false);
        ApplyNavButtonStyle(_androidNavButton, false);
    }

    private async void RestartServices_Click(object sender, RoutedEventArgs e)
    {
        try
        {
            SetServiceButtonsEnabled(false);
            ShowOverviewFeedback(
                "Restarting services",
                "Gateway, Windows Agent, and Tunnel are being restarted.",
                InfoBarSeverity.Informational,
                autoClose: false);
            await _supervisor.RestartAsync();
            ApplySupervisorSnapshot(_supervisor.Current);
            var allServicesHealthy = _supervisor.Current.Gateway.IsHealthy
                && _supervisor.Current.Agent.IsHealthy
                && _supervisor.Current.Tunnel.IsHealthy;
            ShowOverviewFeedback(
                allServicesHealthy
                    ? "Services restarted"
                    : "Restart needs attention",
                allServicesHealthy
                    ? "Gateway is healthy, the Windows Agent is connected, and the Tunnel is running."
                    : "Open the logs to inspect the failed service.",
                allServicesHealthy
                    ? InfoBarSeverity.Success
                    : InfoBarSeverity.Warning,
                autoClose: true);
        }
        catch (Exception ex)
        {
            await DesktopLog.WriteAsync("Service restart from Overview failed.", ex);
            ShowOverviewFeedback(
                "Service restart failed",
                ex.Message,
                InfoBarSeverity.Error,
                autoClose: false);
        }
        finally
        {
            SetServiceButtonsEnabled(true);
        }
    }

    private async void RefreshServices_Click(object sender, RoutedEventArgs e)
    {
        try
        {
            SetServiceButtonsEnabled(false);
            await _supervisor.RefreshAsync();
            ApplySupervisorSnapshot(_supervisor.Current);
            await RefreshActivationStatusAsync(showErrors: true);
        }
        catch (Exception ex)
        {
            await DesktopLog.WriteAsync("Manual service refresh failed.", ex);
            ShowOverviewFeedback(
                "Refresh failed",
                ex.Message,
                InfoBarSeverity.Error,
                autoClose: false);
        }
        finally
        {
            SetServiceButtonsEnabled(true);
        }
    }

    private async void CheckUpdates_Click(object sender, RoutedEventArgs e) =>
        await CheckForUpdatesAsync(isManual: true);

    private async void RefreshDevices_Click(object sender, RoutedEventArgs e) =>
        await RefreshDeviceSelectionAsync(showErrors: true);

    private async void DefaultDeviceComboBox_SelectionChanged(object sender, System.Windows.Controls.SelectionChangedEventArgs e)
    {
        if (_ignoreDeviceSelection || DefaultDeviceComboBox.SelectedItem is not DeviceChoice choice)
            return;

        try
        {
            SetServiceButtonsEnabled(false);
            await _deviceSelectionService.SetDefaultDeviceAsync(_supervisor.Current.GatewayUrl, choice.DeviceId);
            await RefreshDeviceSelectionAsync(showErrors: false);
            ShowOverviewFeedback(
                "Default device selected",
                $"AgentBridge will use {choice.Label} when tools do not specify a device.",
                InfoBarSeverity.Success,
                autoClose: true);
        }
        catch (Exception ex) when (ex is System.Net.Http.HttpRequestException
                                      or TaskCanceledException
                                      or InvalidOperationException)
        {
            await DesktopLog.WriteAsync("Default device selection failed.", ex);
            ShowOverviewFeedback(
                "Could not select device",
                ex.Message,
                InfoBarSeverity.Error,
                autoClose: false);
        }
        finally
        {
            SetServiceButtonsEnabled(true);
        }
    }

    private async Task RefreshDeviceSelectionAsync(bool showErrors)
    {
        if (_supervisor.IsSharedGateway)
            return;

        if (_isRefreshingDevices)
            return;

        _isRefreshingDevices = true;
        RefreshDevicesButton.IsEnabled = false;

        try
        {
            var response = await _deviceSelectionService.GetDevicesAsync(_supervisor.Current.GatewayUrl);
            var currentDeviceId = _supervisor.Current.DeviceId;
            var preferredDeviceId = response.PreferredDeviceId;

            _ignoreDeviceSelection = true;
            _deviceChoices.Clear();
            foreach (var device in response.Devices)
            {
                var isThisComputer = string.Equals(device.DeviceId, currentDeviceId, StringComparison.OrdinalIgnoreCase);
                var label = isThisComputer
                    ? "This computer"
                    : string.IsNullOrWhiteSpace(device.Label) ? device.DeviceId : device.Label;
                if (!isThisComputer && !string.IsNullOrWhiteSpace(device.DisplayName) && !string.Equals(label, device.DisplayName, StringComparison.Ordinal))
                    label = device.DisplayName;

                _deviceChoices.Add(new DeviceChoice
                {
                    DeviceId = device.DeviceId,
                    Label = label,
                    Online = device.Online,
                    Preferred = device.Preferred
                });
            }

            DefaultDeviceComboBox.SelectedValue = !string.IsNullOrWhiteSpace(preferredDeviceId)
                ? preferredDeviceId
                : _deviceChoices.Count == 1 ? _deviceChoices[0].DeviceId : null;
            _ignoreDeviceSelection = false;

            if (_deviceChoices.Count > 1 && string.IsNullOrWhiteSpace(preferredDeviceId) && showErrors)
            {
                ShowOverviewFeedback(
                    "Choose a default device",
                    "Multiple desktop agents are online. Pick the one AgentBridge should use by default.",
                    InfoBarSeverity.Informational,
                    autoClose: false);
            }
        }
        catch (Exception ex) when (ex is System.Net.Http.HttpRequestException
                                      or TaskCanceledException
                                      or System.Text.Json.JsonException
                                      or InvalidOperationException)
        {
            await DesktopLog.WriteAsync("Device list refresh failed.", ex);
            if (showErrors)
            {
                ShowOverviewFeedback(
                    "Could not load devices",
                    ex.Message,
                    InfoBarSeverity.Error,
                    autoClose: false);
            }
        }
        finally
        {
            _ignoreDeviceSelection = false;
            _isRefreshingDevices = false;
            RefreshDevicesButton.IsEnabled = true;
        }
    }

    private async Task CheckForUpdatesAsync(bool isManual)
    {
        if (_isCheckingForUpdates)
            return;

        _isCheckingForUpdates = true;
        CheckUpdatesButton.IsEnabled = false;

        try
        {
            if (isManual)
            {
                ShowOverviewFeedback(
                    "Checking for updates",
                    "Looking for a newer AgentBridge release.",
                    InfoBarSeverity.Informational,
                    autoClose: false);
            }

            var result = await _updateService.CheckAsync(force: isManual);
            if (result.IsSkipped)
                return;

            if (!result.IsUpdateAvailable || result.Manifest is null)
            {
                if (isManual)
                {
                    ShowOverviewFeedback(
                        "No update available",
                        result.Message,
                        InfoBarSeverity.Success,
                        autoClose: true);
                }

                return;
            }

            var latestVersion = result.LatestVersion?.ToString() ?? result.Manifest.Version;
            var answer = System.Windows.MessageBox.Show(
                this,
                $"AgentBridge {latestVersion} is available.\n\nDownload and start the installer now?",
                "Update available",
                System.Windows.MessageBoxButton.YesNo,
                System.Windows.MessageBoxImage.Information);

            if (answer != System.Windows.MessageBoxResult.Yes)
            {
                ShowOverviewFeedback(
                    "Update postponed",
                    $"AgentBridge {latestVersion} is available when you are ready.",
                    InfoBarSeverity.Informational,
                    autoClose: true);
                return;
            }

            ShowOverviewFeedback(
                "Downloading update",
                $"Downloading AgentBridge {latestVersion} and verifying SHA-256.",
                InfoBarSeverity.Informational,
                autoClose: false);

            var downloaded = await _updateService.DownloadPackageAsync(result.Manifest);
            var installAnswer = System.Windows.MessageBox.Show(
                this,
                $"AgentBridge {downloaded.Version} was downloaded and verified.\n\nStart the installer now?",
                "Install update",
                System.Windows.MessageBoxButton.YesNo,
                System.Windows.MessageBoxImage.Information);

            if (installAnswer != System.Windows.MessageBoxResult.Yes)
            {
                ShowOverviewFeedback(
                    "Update downloaded",
                    downloaded.FilePath,
                    InfoBarSeverity.Success,
                    autoClose: false);
                return;
            }

            Process.Start(new ProcessStartInfo
            {
                FileName = downloaded.FilePath,
                UseShellExecute = true,
                Arguments = "/SP- /CLOSEAPPLICATIONS"
            });

            ShowOverviewFeedback(
                "Installer started",
                "Follow the installer to finish updating AgentBridge.",
                InfoBarSeverity.Success,
                autoClose: false);
        }
        catch (Exception ex) when (ex is System.Net.Http.HttpRequestException
                                      or IOException
                                      or UnauthorizedAccessException
                                      or InvalidDataException
                                      or InvalidOperationException
                                      or System.Text.Json.JsonException)
        {
            await DesktopLog.WriteAsync("Update check failed.", ex);
            if (isManual)
            {
                ShowOverviewFeedback(
                    "Update check failed",
                    ex.Message,
                    InfoBarSeverity.Error,
                    autoClose: false);
            }
        }
        finally
        {
            _isCheckingForUpdates = false;
            CheckUpdatesButton.IsEnabled = true;
        }
    }

    private void OpenLogs_Click(object sender, RoutedEventArgs e)
    {
        try
        {
            Directory.CreateDirectory(_supervisor.Current.LogsDirectory);
            Process.Start(new ProcessStartInfo
            {
                FileName = _supervisor.Current.LogsDirectory,
                UseShellExecute = true
            });
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or InvalidOperationException)
        {
            ShowOverviewFeedback(
                "Could not open logs",
                ex.Message,
                InfoBarSeverity.Error,
                autoClose: false);
        }
    }

    private async void AddWorkspace_Click(object sender, RoutedEventArgs e)
    {
        var dialog = new WorkspaceDialog(
            existing: null,
            reservedAliases: _workspaces.Select(workspace => workspace.Alias).ToArray())
        {
            Owner = this
        };

        if (dialog.ShowDialog() != true || dialog.Result is null)
            return;

        _workspaces.Add(dialog.Result);
        await SaveAndRefreshAsync("Workspace added");
    }

    private async void EditWorkspace_Click(object sender, RoutedEventArgs e)
    {
        if (sender is not FrameworkElement { Tag: WorkspaceConfigurationEntry existing })
            return;

        var dialog = new WorkspaceDialog(
            existing,
            _workspaces
                .Where(workspace => !ReferenceEquals(workspace, existing))
                .Select(workspace => workspace.Alias)
                .ToArray())
        {
            Owner = this
        };

        if (dialog.ShowDialog() != true || dialog.Result is null)
            return;

        var index = _workspaces.IndexOf(existing);
        if (index >= 0)
            _workspaces[index] = dialog.Result;

        await SaveAndRefreshAsync("Workspace updated");
    }

    private async void RemoveWorkspace_Click(object sender, RoutedEventArgs e)
    {
        if (sender is not FrameworkElement { Tag: WorkspaceConfigurationEntry workspace })
            return;

        var answer = System.Windows.MessageBox.Show(
            this,
            $"Remove workspace '{workspace.Alias}'?\n\nThe folder and its files will not be deleted.",
            "Remove workspace",
            System.Windows.MessageBoxButton.YesNo,
            System.Windows.MessageBoxImage.Warning);

        if (answer != System.Windows.MessageBoxResult.Yes)
            return;

        _workspaces.Remove(workspace);
        await SaveAndRefreshAsync("Workspace removed");
    }

    private void HideToTray_Click(object sender, RoutedEventArgs e) => Hide();

    private async Task ReloadAsync()
    {
        try
        {
            var workspaces = await _store.LoadAsync();
            _workspaces.Clear();
            foreach (var workspace in workspaces)
                _workspaces.Add(workspace);

            UpdateEmptyState();
        }
        catch (Exception ex) when (
            ex is IOException or UnauthorizedAccessException or System.Text.Json.JsonException)
        {
            ShowWorkspaceFeedback(
                "Configuration could not be loaded",
                ex.Message,
                InfoBarSeverity.Error,
                autoClose: false);
        }
    }

    private async Task SaveAndRefreshAsync(string title)
    {
        try
        {
            SetBusy(true);
            await _store.SaveAsync(_workspaces);
            await ReloadAsync();
            var restarted = await _supervisor.RestartAgentAsync();
            ShowWorkspaceFeedback(
                title,
                restarted
                    ? "Saved. Windows Agent restarted with the new access policy."
                    : "Saved. The connected Agent is managed externally and must be restarted manually.",
                restarted ? InfoBarSeverity.Success : InfoBarSeverity.Warning,
                autoClose: true);
        }
        catch (Exception ex) when (
            ex is IOException
                or UnauthorizedAccessException
                or InvalidDataException
                or InvalidOperationException
                or System.Text.Json.JsonException)
        {
            await ReloadAsync();
            ShowWorkspaceFeedback(
                "Configuration was not saved",
                ex.Message,
                InfoBarSeverity.Error,
                autoClose: false);
        }
        finally
        {
            SetBusy(false);
        }
    }

    private void SetBusy(bool isBusy)
    {
        IsEnabled = !isBusy;
        Cursor = isBusy ? Cursors.Wait : null;
    }

    private void SetServiceButtonsEnabled(bool enabled)
    {
        RestartServicesButton.IsEnabled = enabled;
        RefreshServicesButton.IsEnabled = enabled;
        OpenLogsButton.IsEnabled = enabled;
        CheckUpdatesButton.IsEnabled = enabled && !_isCheckingForUpdates;
        RefreshDevicesButton.IsEnabled = enabled && !_isRefreshingDevices;
    }

    private void UpdateEmptyState()
    {
        EmptyState.Visibility = _workspaces.Count == 0
            ? Visibility.Visible
            : Visibility.Collapsed;
        WorkspaceList.Visibility = _workspaces.Count == 0
            ? Visibility.Collapsed
            : Visibility.Visible;
    }

    private void OnSupervisorSnapshotChanged(SupervisorSnapshot snapshot)
    {
        if (!Dispatcher.CheckAccess())
        {
            Dispatcher.BeginInvoke(() => ApplySupervisorSnapshot(snapshot));
            return;
        }

        ApplySupervisorSnapshot(snapshot);
    }

    private void ApplySupervisorSnapshot(SupervisorSnapshot snapshot)
    {
        var shared = _supervisor.IsSharedGateway;
        SharedGatewayButton.Content = _supervisor.IsSharedDevicePaired ? "ChatGPT connection" : "Connect to ChatGPT";
        ActivateDeviceButton.Visibility = ActivationStatusBadge.Visibility = shared ? Visibility.Collapsed : Visibility.Visible;
        DefaultDeviceComboBox.IsEnabled = !shared;
        RefreshDevicesButton.IsEnabled = !shared;
        if (_toolsNavButton is not null)
            _toolsNavButton.Visibility = shared ? Visibility.Collapsed : Visibility.Visible;
        if (_androidNavButton is not null)
            _androidNavButton.Visibility = shared ? Visibility.Collapsed : Visibility.Visible;
        GatewayStatusText.Text = BuildServiceSummary(snapshot.Gateway, "Online");
        AgentStatusText.Text = BuildServiceSummary(snapshot.Agent, "Connected");
        TunnelStatusText.Text = BuildServiceSummary(snapshot.Tunnel, "Running");

        GatewayCard.ToolTip = $"{snapshot.Gateway.Detail}\n{BuildProcessMeta(snapshot.Gateway)}";
        AgentCard.ToolTip = $"{snapshot.Agent.Detail}\n{BuildProcessMeta(snapshot.Agent)}";
        TunnelCard.ToolTip = $"{snapshot.Tunnel.Detail}\n{BuildProcessMeta(snapshot.Tunnel)}";

        ApplyStatusBadge(GatewayStatusBadge, GatewayStatusDot, GatewayStatusText, snapshot.Gateway.State);
        ApplyStatusBadge(AgentStatusBadge, AgentStatusDot, AgentStatusText, snapshot.Agent.State);
        ApplyStatusBadge(TunnelStatusBadge, TunnelStatusDot, TunnelStatusText, snapshot.Tunnel.State);

        DeviceIdText.Text = string.IsNullOrWhiteSpace(snapshot.DeviceId)
            ? "This computer: preparing…"
            : $"This computer: {snapshot.DeviceId}";
        GatewayUrlText.Text = snapshot.GatewayUrl;
        TunnelUrlText.Text = shared
            ? "Not required"
            : !string.IsNullOrWhiteSpace(snapshot.PublicTunnelUrl)
            ? snapshot.PublicTunnelUrl
            : (snapshot.Tunnel.IsHealthy ? "Active (no public domain)" : "Preparing tunnel…");
        CopyTunnelUrlButton.IsEnabled = !string.IsNullOrWhiteSpace(snapshot.PublicTunnelUrl);
        OpenTunnelUrlButton.IsEnabled = !string.IsNullOrWhiteSpace(snapshot.PublicTunnelUrl);
        LogsDirectoryText.Text = snapshot.LogsDirectory;
        LastCheckedText.Text = snapshot.UpdatedAtUtc.ToLocalTime().ToString("yyyy-MM-dd HH:mm:ss");

        if (snapshot.Gateway.IsHealthy && snapshot.Agent.IsHealthy && (shared || snapshot.Tunnel.IsHealthy))
        {
            OverallStatusText.Text = "All systems operational";
            ApplyStatusBadge(OverallStatusBorder, OverallStatusDot, OverallStatusText, ManagedServiceState.Running);
        }
        else if (snapshot.Gateway.State == ManagedServiceState.External
                 || snapshot.Agent.State == ManagedServiceState.External
                 || snapshot.Tunnel.State == ManagedServiceState.External)
        {
            OverallStatusText.Text = "External services detected";
            ApplyStatusBadge(OverallStatusBorder, OverallStatusDot, OverallStatusText, ManagedServiceState.Starting);
        }
        else if (snapshot.Gateway.State == ManagedServiceState.Error
                 || snapshot.Agent.State == ManagedServiceState.Error
                 || snapshot.Tunnel.State == ManagedServiceState.Error)
        {
            OverallStatusText.Text = "Attention needed";
            ApplyStatusBadge(OverallStatusBorder, OverallStatusDot, OverallStatusText, ManagedServiceState.Error);
        }
        else if (shared && !_supervisor.IsSharedDevicePaired)
        {
            OverallStatusText.Text = "Pair this computer";
            ApplyStatusBadge(OverallStatusBorder, OverallStatusDot, OverallStatusText, ManagedServiceState.Stopped);
        }
        else
        {
            OverallStatusText.Text = "Starting services";
            ApplyStatusBadge(OverallStatusBorder, OverallStatusDot, OverallStatusText, ManagedServiceState.Starting);
        }

        UpdateSupervisorDependentPages();
    }

    private void UpdateSupervisorDependentPages()
    {
        UpdateRuntimeProcessPageIfVisible();
    }

    private static string BuildServiceSummary(ManagedServiceStatus status, string healthySummary) =>
        status.IsHealthy ? healthySummary : status.Summary;

    private static string BuildProcessMeta(ManagedServiceStatus status)
    {
        if (status.ProcessId is int processId)
        {
            return status.IsManaged
                ? $"Managed • PID {processId}"
                : $"PID {processId}";
        }

        return status.State == ManagedServiceState.External
            ? "External process"
            : "No active process";
    }

    private static readonly System.Windows.Media.Brush SuccessBadgeBg = new System.Windows.Media.SolidColorBrush(System.Windows.Media.Color.FromRgb(0x05, 0x96, 0x69));
    private static readonly System.Windows.Media.Brush SuccessBadgeBorder = System.Windows.Media.Brushes.Transparent;
    private static readonly System.Windows.Media.Brush SuccessBadgeText = System.Windows.Media.Brushes.White;

    private static readonly System.Windows.Media.Brush WarningBadgeBg = new System.Windows.Media.SolidColorBrush(System.Windows.Media.Color.FromRgb(0xD9, 0x77, 0x06));
    private static readonly System.Windows.Media.Brush WarningBadgeBorder = System.Windows.Media.Brushes.Transparent;
    private static readonly System.Windows.Media.Brush WarningBadgeText = System.Windows.Media.Brushes.White;

    private static readonly System.Windows.Media.Brush DangerBadgeBg = new System.Windows.Media.SolidColorBrush(System.Windows.Media.Color.FromRgb(0xDC, 0x26, 0x26));
    private static readonly System.Windows.Media.Brush DangerBadgeBorder = System.Windows.Media.Brushes.Transparent;
    private static readonly System.Windows.Media.Brush DangerBadgeText = System.Windows.Media.Brushes.White;

    private void ApplyStatusBadge(System.Windows.Controls.Border? badge, System.Windows.Shapes.Ellipse? dot, System.Windows.Controls.TextBlock? text, ManagedServiceState state)
    {
        if (text is null)
            return;

        var (bg, border, fg) = state switch
        {
            ManagedServiceState.Running or ManagedServiceState.External
                => (SuccessBadgeBg, SuccessBadgeBorder, SuccessBadgeText),
            ManagedServiceState.Error
                => (DangerBadgeBg, DangerBadgeBorder, DangerBadgeText),
            _ => (WarningBadgeBg, WarningBadgeBorder, WarningBadgeText)
        };

        if (badge is not null)
        {
            badge.Background = bg;
            badge.BorderBrush = border;
            badge.BorderThickness = new System.Windows.Thickness(0);
        }
        if (dot is not null)
            dot.Fill = fg;

        text.Foreground = fg;
    }

    private Brush GetStatusBrush(ManagedServiceState state) => state switch
    {
        ManagedServiceState.Running or ManagedServiceState.External
            => GetResourceBrush("AgentBridgeSuccessBrush"),
        ManagedServiceState.Error
            => GetResourceBrush("AgentBridgeDangerBrush"),
        ManagedServiceState.Starting
            => GetResourceBrush("AgentBridgeWarningBrush"),
        _ => GetResourceBrush("AgentBridgeSubtleBrush")
    };

    private Brush GetResourceBrush(string key) =>
        FindResource(key) as Brush ?? Brushes.Gray;

    private void ShowWorkspaceFeedback(
        string title,
        string message,
        InfoBarSeverity severity,
        bool autoClose)
    {
        _feedbackTimer.Stop();
        FeedbackInfoBar.Title = title;
        FeedbackInfoBar.Message = message;
        FeedbackInfoBar.Severity = severity;
        FeedbackInfoBar.IsOpen = true;

        if (autoClose)
            _feedbackTimer.Start();
    }

    private void ShowOverviewFeedback(
        string title,
        string message,
        InfoBarSeverity severity,
        bool autoClose)
    {
        _feedbackTimer.Stop();
        OverviewInfoBar.Title = title;
        OverviewInfoBar.Message = message;
        OverviewInfoBar.Severity = severity;
        OverviewInfoBar.IsOpen = true;

        if (autoClose)
            _feedbackTimer.Start();
    }

    private void CopyTunnelUrl_Click(object sender, RoutedEventArgs e)
    {
        var url = _supervisor.Current.PublicTunnelUrl;
        if (string.IsNullOrWhiteSpace(url))
            return;

        try
        {
            Clipboard.SetText(url);
            ShowOverviewFeedback(
                "Tunnel URL copied",
                url,
                InfoBarSeverity.Success,
                autoClose: true);
        }
        catch (Exception ex)
        {
            ShowOverviewFeedback(
                "Could not copy URL",
                ex.Message,
                InfoBarSeverity.Error,
                autoClose: false);
        }
    }

    private void OpenTunnelUrl_Click(object sender, RoutedEventArgs e)
    {
        var url = _supervisor.Current.PublicTunnelUrl;
        if (string.IsNullOrWhiteSpace(url))
            return;

        try
        {
            Process.Start(new ProcessStartInfo
            {
                FileName = url,
                UseShellExecute = true
            });
        }
        catch (Exception ex)
        {
            ShowOverviewFeedback(
                "Could not open URL",
                ex.Message,
                InfoBarSeverity.Error,
                autoClose: false);
        }
    }

    private void FeedbackTimer_Tick(object? sender, EventArgs e)
    {
        _feedbackTimer.Stop();
        FeedbackInfoBar.IsOpen = false;
        OverviewInfoBar.IsOpen = false;
        if (_toolInfoBar is not null)
            _toolInfoBar.IsOpen = false;
        if (_runtimeInfoBar is not null)
            _runtimeInfoBar.IsOpen = false;
    }
}
