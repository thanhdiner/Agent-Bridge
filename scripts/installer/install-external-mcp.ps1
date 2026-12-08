[CmdletBinding()]
param([string]$DataDirectory, [switch]$RustShared, [switch]$UseBundledBrowser)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
if ($PSVersionTable.PSEdition -eq 'Desktop') {
    # Setup can inherit a module search path from PowerShell 7 or another launcher.
    Import-Module "$PSHOME\Modules\Microsoft.PowerShell.Utility" -Scope Local -Force
    Import-Module "$PSHOME\Modules\Microsoft.PowerShell.Archive" -Scope Local -Force
}
if (!$DataDirectory) {
    $DataDirectory = Join-Path $env:LOCALAPPDATA $(if ($RustShared) { 'AgentBridge-Rust' } else { 'AgentBridge' })
}
$rustProfilePath = Join-Path $PSScriptRoot 'rust-shared-external.json'
if ($RustShared) {
    $rustProfile = Get-Content -LiteralPath $rustProfilePath -Raw | ConvertFrom-Json
    $nativeProviders = @('memory', 'fetch-mcp', 'sequential-thinking', 'context7', 'github-mcp')
    $rustProviders = @($rustProfile.externalMcp.enabled | Where-Object { $_ -notin $nativeProviders })
}
$data = [IO.Path]::GetFullPath($DataDirectory)
$root = Join-Path $data 'external-mcp'
New-Item -ItemType Directory -Path $root -Force | Out-Null
if ($RustShared) {
    try {
        $packLock = [IO.File]::Open((Join-Path $root 'install.lock'), 'OpenOrCreate', 'ReadWrite', 'None')
    } catch [IO.IOException] {
        throw 'Another AgentBridge Full Pack install is running. Wait for it to finish and retry.'
    }
}

function Show-PackProgress([string]$Message) {
    Write-Host "AgentBridge: $Message"
    if ($RustShared) {
        [IO.File]::WriteAllText((Join-Path $root 'install-progress.txt'), $Message, [Text.UTF8Encoding]::new($false))
    }
}

$architecture = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
switch ($architecture) {
    'X64' {
        $nodePlatform = 'x64'
        $uvPlatform = 'x86_64'
        $gitPlatform = '64-bit'
        $nodeHash = 'e612af99f626ab415ea225af6bce5c971feb448cb5cae250bb1c3fa50c5f7d9f'
        $uvHash = '02ad29f07e674d68726ba3bb1ff25b335d83515756e2b1a194bb56c3cc30e07c'
        $gitHash = '4a92850b6e917da4fd010669b614b55dccf5b0ec333a534cc4be4700dfefdafd'
        $pwshHash = '7d871531806eb1646264e4bbabd9f0c30c23355591bc756bb9909448c29ae166'
    }
    'ARM64' {
        $nodePlatform = 'arm64'
        $uvPlatform = 'aarch64'
        $gitPlatform = 'arm64'
        $nodeHash = 'b3cc74a295b39d4f273271e96f58c06dd2b35757ca12abec64c7d0598b434f14'
        $uvHash = 'c24ef88c44c5e6be3daa7357c0cd8419a88de74c5d01f4ff403e06b765249788'
        $gitHash = '96571e442e90523a90e5fd8661b4c4e43bc192910f3c6db938816e6955b4cc8c'
        $pwshHash = '1d36ecac1d8f5ac9577cfdfc426af41f3e90cbca6c52445e7db167f532b3a7ab'
    }
    default { throw "Unsupported Windows architecture: $architecture" }
}

function New-Stage {
    $path = Join-Path $root ('stage-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $path | Select-Object -ExpandProperty FullName
}

function Remove-Stage([string]$Path) {
    $resolved = (Get-Item -LiteralPath $Path -Force).FullName
    if ([IO.Path]::GetDirectoryName($resolved) -ne $root -or
        [IO.Path]::GetFileName($resolved) -notmatch '^stage-[a-f0-9]{32}$') {
        throw "Unexpected setup staging path: $resolved"
    }
    Remove-Item -LiteralPath $resolved -Recurse -Force
}

function Publish-Directory([string]$Source, [string]$Destination) {
    $sourcePath = (Get-Item -LiteralPath $Source -Force).FullName
    $destinationPath = [IO.Path]::GetFullPath($Destination)
    if (!$sourcePath.StartsWith($root + '\stage-', [StringComparison]::OrdinalIgnoreCase) -or
        [IO.Path]::GetDirectoryName($destinationPath) -ne $root) {
        throw 'Provider publish paths are outside the setup directory.'
    }
    try {
        [IO.Directory]::Move($sourcePath, $destinationPath)
    }
    catch [IO.IOException] {
        if (!(Test-Path -LiteralPath $destinationPath -PathType Container)) { throw }
    }
}

function Install-Archive([string]$Name, [string]$Url, [string]$Sha256, [string]$Folder, [string]$Entry) {
    $destination = Join-Path $root $Name
    $executable = Join-Path $destination $Entry
    if (Test-Path -LiteralPath $executable -PathType Leaf) { return $executable }

    Show-PackProgress "Downloading $Name"
    $stage = New-Stage
    try {
        $archive = Join-Path $stage 'download.zip'
        try {
            Invoke-WebRequest -Uri $Url -UseBasicParsing -OutFile $archive -TimeoutSec 120
        }
        catch {
            $curl = Join-Path $env:SystemRoot 'System32\curl.exe'
            if (!(Test-Path -LiteralPath $curl -PathType Leaf)) { throw }
            Write-Host "Retrying download for $Name after Windows PowerShell reported: $($_.Exception.Message)"
            Invoke-Checked $curl @('--fail', '--silent', '--show-error', '--location', '--retry', '2',
                '--connect-timeout', '15', '--max-time', '180', '--output', $archive, $Url)
        }
        Show-PackProgress ("Verifying {0} ({1:N1} MiB downloaded)" -f $Name, ((Get-Item -LiteralPath $archive).Length / 1MB))
        if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $Sha256) {
            throw "SHA-256 verification failed for $Name."
        }
        $extracted = Join-Path $stage 'payload'
        Expand-Archive -LiteralPath $archive -DestinationPath $extracted
        if ($Folder) { $extracted = Join-Path $extracted $Folder }
        if (!(Test-Path -LiteralPath (Join-Path $extracted $Entry) -PathType Leaf)) {
            throw "The $Name archive is missing $Entry."
        }
        Publish-Directory $extracted $destination
    }
    finally {
        Remove-Stage $stage
    }
    if (!(Test-Path -LiteralPath $executable -PathType Leaf)) { throw "Incomplete install: $Name" }
    return $executable
}

function Invoke-Checked([string]$Executable, [string[]]$Arguments) {
    & $Executable @Arguments | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "$([IO.Path]::GetFileName($Executable)) exited with code $LASTEXITCODE." }
}

$nodeVersion = '24.22.3'
$nodeArchive = "node-v$nodeVersion-win-$nodePlatform"
$node = Install-Archive "node-$nodeVersion-$nodePlatform" "https://nodejs.org/dist/v$nodeVersion/$nodeArchive.zip" $nodeHash $nodeArchive 'node.exe'
$gitDirectory = $null
$managedGit = $null
$managedPwsh = $null
if (!$RustShared) {
    $uv = Install-Archive "uv-0.11.23-$uvPlatform" "https://github.com/astral-sh/uv/releases/download/0.11.23/uv-$uvPlatform-pc-windows-msvc.zip" $uvHash '' 'uv.exe'
    $git = Install-Archive "git-2.56.1-$gitPlatform" "https://github.com/git-for-windows/git/releases/download/v2.56.1.windows.1/MinGit-2.56.1-$gitPlatform.zip" $gitHash '' 'cmd\git.exe'
    $gitDirectory = Split-Path -Parent $git
} else {
    if (!(Get-Command git.exe -ErrorAction SilentlyContinue)) {
        $managedGit = Install-Archive "git-2.56.1-$gitPlatform" "https://github.com/git-for-windows/git/releases/download/v2.56.1.windows.1/MinGit-2.56.1-$gitPlatform.zip" $gitHash '' 'cmd\git.exe'
    }
    $systemPwsh = Join-Path $env:ProgramFiles 'PowerShell\7\pwsh.exe'
    if (!(Test-Path -LiteralPath $systemPwsh -PathType Leaf) -and !(Get-Command pwsh.exe -ErrorAction SilentlyContinue)) {
        $managedPwsh = Install-Archive "powershell-7.6.10-$nodePlatform" "https://github.com/PowerShell/PowerShell/releases/download/v7.6.10/PowerShell-7.6.10-win-$nodePlatform.zip" $pwshHash '' 'pwsh.exe'
    }
    if ((& $node --version) -ne "v$nodeVersion") { throw 'The installed private Node.js runtime has the wrong version.' }
}
$npm = Join-Path (Split-Path -Parent $node) 'node_modules\npm\bin\npm-cli.js'

$npmProviders = [ordered]@{
    'chrome-devtools' = @('chrome-devtools-mcp', '1.14.0')
    'playwright' = @('@playwright/mcp', '0.0.86')
    'puppeteer' = @('@modelcontextprotocol/server-puppeteer', '2025.5.12')
    'filesystem' = @('@modelcontextprotocol/server-filesystem', '2.4.1')
    'github-mcp' = @('@modelcontextprotocol/server-github', '2025.4.8')
    'context7' = @('@upstash/context7-mcp', '4.9.1')
    'memory' = @('@modelcontextprotocol/server-memory', '2.2.2')
    'sequential-thinking' = @('@modelcontextprotocol/server-sequential-thinking', '2.2.0')
}
$pythonProviders = [ordered]@{
    'git-mcp' = @('mcp-server-git', '2026.11.27')
    'fetch-mcp' = @('mcp-server-fetch', '2026.11.27')
}

function Get-NpmEntry([string]$Directory, [string]$Package, [string]$Version) {
    $module = [IO.Path]::GetFullPath((Join-Path (Join-Path $Directory 'node_modules') $Package))
    $manifest = Get-Content -LiteralPath (Join-Path $module 'package.json') -Raw | ConvertFrom-Json
    if ($manifest.version -ne $Version) { throw "Unexpected version of $Package." }
    $entry = if ($manifest.bin -is [string]) { $manifest.bin } else {
        $bins = @($manifest.bin.PSObject.Properties)
        $bin = $bins | Where-Object Name -eq (($Package -split '/')[-1]) | Select-Object -First 1
        if (!$bin -and $bins.Count -eq 1) { $bin = $bins[0] }
        $bin.Value
    }
    if ([string]::IsNullOrWhiteSpace($entry)) { throw "Missing launch entry for $Package." }
    $fullPath = [IO.Path]::GetFullPath((Join-Path $module $entry))
    if (!$fullPath.StartsWith($module + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase) -or
        !(Test-Path -LiteralPath $fullPath -PathType Leaf)) {
        throw "Invalid launch entry for $Package."
    }
    return $fullPath
}

$launchers = [ordered]@{}
$paths = @((Split-Path -Parent $node), $gitDirectory, $env:PATH) | Where-Object { $_ }
$variables = @{
    PATH = $paths -join ';'
    PUPPETEER_SKIP_DOWNLOAD = 'true'
    PUPPETEER_SKIP_CHROMIUM_DOWNLOAD = 'true'
    UV_PYTHON_INSTALL_DIR = Join-Path $root 'python'
    UV_TOOL_DIR = Join-Path $root 'python-tools'
    UV_TOOL_BIN_DIR = Join-Path $root 'python-bin'
    UV_CACHE_DIR = Join-Path $root 'uv-cache'
    PLAYWRIGHT_BROWSERS_PATH = Join-Path $root 'browsers'
}
$originalEnvironment = @{}
if ($RustShared) {
    $variables.NODE_OPTIONS = $null
    $variables.PLAYWRIGHT_DOWNLOAD_HOST = $null
    $variables.PLAYWRIGHT_CHROMIUM_DOWNLOAD_HOST = $null
    $variables.PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD = $null
    $variables.PLAYWRIGHT_DOWNLOAD_CONNECTION_TIMEOUT = '90000'
}
foreach ($key in $variables.Keys) {
    $originalEnvironment[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
    [Environment]::SetEnvironmentVariable($key, $variables[$key], 'Process')
}
try {
    $rustBrowserRoot = $null
    if ($RustShared) {
        $packLockPath = Join-Path $PSScriptRoot 'rust-browser-pack-lock.json'
        $lockHash = (Get-FileHash -LiteralPath $packLockPath -Algorithm SHA256).Hash.Substring(0, 12).ToLowerInvariant()
        $rustBrowserRoot = Join-Path $root "browser-pack-$lockHash-$nodePlatform"
        $valid = Test-Path -LiteralPath $rustBrowserRoot -PathType Container
        if ($valid) {
            try {
                foreach ($name in $rustProviders) {
                    $package, $version = $npmProviders[$name]
                    $null = Get-NpmEntry $rustBrowserRoot $package $version
                }
            } catch { $valid = $false }
        }
        if (!$valid) {
            if (Test-Path -LiteralPath $rustBrowserRoot) {
                $quarantine = Join-Path $root ('incomplete-browser-pack-' + [Guid]::NewGuid().ToString('N'))
                [IO.Directory]::Move($rustBrowserRoot, $quarantine)
            }
            Show-PackProgress 'Installing locked Chrome DevTools and Playwright packages'
            $stage = New-Stage
            try {
                [IO.File]::Copy($packLockPath, (Join-Path $stage 'package-lock.json'))
                [IO.File]::Copy((Join-Path $PSScriptRoot 'rust-browser-pack.json'), (Join-Path $stage 'package.json'))
                $npmConfig = Join-Path $stage 'empty.npmrc'
                [IO.File]::WriteAllText($npmConfig, '')
                $npmArgs = @($npm, 'ci', '--prefix', $stage, '--ignore-scripts', '--no-fund', '--no-audit',
                    '--registry=https://registry.npmjs.org', '--userconfig', $npmConfig, '--cache', (Join-Path $root 'npm-cache'),
                    '--prefer-offline', '--fetch-retries=2', '--fetch-timeout=90000')
                Invoke-Checked $node $npmArgs
                foreach ($name in $rustProviders) {
                    $package, $version = $npmProviders[$name]
                    $null = Get-NpmEntry $stage $package $version
                }
                $payload = Join-Path $stage 'node_modules'
                $slot = Join-Path $stage 'complete'
                New-Item -ItemType Directory -Path $slot | Out-Null
                [IO.Directory]::Move($payload, (Join-Path $slot 'node_modules'))
                Publish-Directory $slot $rustBrowserRoot
            } finally { Remove-Stage $stage }
        }
    }
    foreach ($name in $npmProviders.Keys) {
        if ($RustShared -and $name -notin $rustProviders) { continue }
        $package, $version = $npmProviders[$name]
        $directory = if ($RustShared) { $rustBrowserRoot } else { Join-Path $root "$name-$version-$nodePlatform" }
        if (!$RustShared -and !(Test-Path -LiteralPath $directory -PathType Container)) {
            Write-Host "Installing $name"
            $stage = New-Stage
            try {
                $payload = Join-Path $stage 'package'
                New-Item -ItemType Directory -Path $payload | Out-Null
                Invoke-Checked $node @($npm, 'install', '--prefix', $payload, '--no-save', '--no-package-lock', '--no-fund', '--no-audit', '--prefer-offline', '--', "$package@$version")
                $null = Get-NpmEntry $payload $package $version
                Publish-Directory $payload $directory
            }
            finally {
                Remove-Stage $stage
            }
        }
        $launchers[$name] = @{ Package = $package; Version = $version; Command = $node; EntryPoint = Get-NpmEntry $directory $package $version }
    }

    foreach ($name in $pythonProviders.Keys) {
        if ($RustShared -and $name -notin $rustProviders) { continue }
        $package, $version = $pythonProviders[$name]
        Write-Host "Preparing $name"
        $installCommand = @('tool', 'install', '--managed-python', '--python', '3.12', "$package==$version")
        try {
            Invoke-Checked $uv $installCommand
        }
        catch {
            Write-Host "Retrying $name after: $($_.Exception.Message)"
            Start-Sleep -Seconds 2
            Invoke-Checked $uv $installCommand
        }
        $command = Join-Path $env:UV_TOOL_BIN_DIR "$package.exe"
        if (!(Test-Path -LiteralPath $command -PathType Leaf)) { throw "Missing launcher for $name." }
        $launchers[$name] = @{ Package = $package; Version = $version; Command = $command }
    }

    $browser = @($env:ProgramFiles, [Environment]::GetEnvironmentVariable('ProgramFiles(x86)'), $env:LOCALAPPDATA) |
        Where-Object { $_ } |
        ForEach-Object {
            Join-Path $_ 'Google\Chrome\Application\chrome.exe'
            Join-Path $_ 'Microsoft\Edge\Application\msedge.exe'
        } |
        Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
        Select-Object -First 1
    if (!$browser -or $UseBundledBrowser) {
        $playwrightRoot = if ($RustShared) { $rustBrowserRoot } else { Join-Path $root "playwright-$($npmProviders['playwright'][1])-$nodePlatform" }
        $browserModule = Join-Path $playwrightRoot 'node_modules\playwright'
        Show-PackProgress 'Preparing pinned Chromium from the Playwright CDN'
        $browserCli = @((Join-Path $browserModule 'cli.js'), 'install', 'chromium')
        if ($RustShared) { $browserCli += '--no-shell' }
        Invoke-Checked $node $browserCli
        $browser = & $node '-e' 'console.log(require(process.argv[1]).chromium.executablePath())' $browserModule
        if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $browser -PathType Leaf)) { throw 'Chromium installation could not be verified.' }
    }

    $manifest = [ordered]@{
        Servers = $launchers
        Browser = $browser
    }
    if (!$RustShared) {
        $workspace = Join-Path $data 'ExternalWorkspace'
        $memory = Join-Path $data 'mcp-memory'
        New-Item -ItemType Directory -Path $workspace, $memory -Force | Out-Null
        $manifest.GitDirectory = $gitDirectory
        $manifest.Workspace = $workspace
        $manifest.MemoryDirectory = $memory
    } else {
        $manifest.ManagedBrowser = $true
        $manifest.ManagedGit = $managedGit
        $manifest.ManagedPowerShell = $managedPwsh
    }
    if ($RustShared -and $launchers.Count -ne $rustProviders.Count) {
        throw 'A provider in the Rust profile has no installer definition.'
    }
    $manifestPath = Join-Path $root 'providers.json'
    $temporary = Join-Path $root ('providers-' + [Guid]::NewGuid().ToString('N') + '.tmp')
    try {
        [IO.File]::WriteAllText($temporary, ($manifest | ConvertTo-Json -Depth 5), [Text.UTF8Encoding]::new($false))
        if (Test-Path -LiteralPath $manifestPath -PathType Leaf) {
            [IO.File]::Replace($temporary, $manifestPath, [NullString]::Value)
        } else {
            [IO.File]::Move($temporary, $manifestPath)
        }
    }
    finally {
        if (Test-Path -LiteralPath $temporary) { Remove-Item -LiteralPath $temporary -Force }
    }
    if ($RustShared) {
        $configPath = Join-Path $data 'config.json'
        if (!(Test-Path -LiteralPath $configPath)) {
            $stagedConfig = Join-Path $root ('profile-' + [Guid]::NewGuid().ToString('N') + '.tmp')
            try {
                [IO.File]::Copy($rustProfilePath, $stagedConfig)
                [IO.File]::Move($stagedConfig, $configPath)
            }
            catch [IO.IOException] {
                if (!(Test-Path -LiteralPath $configPath -PathType Leaf)) { throw }
            }
            finally {
                if (Test-Path -LiteralPath $stagedConfig) { Remove-Item -LiteralPath $stagedConfig -Force }
            }
        }
        else {
            $before = [IO.File]::ReadAllText($configPath)
            $settings = $before | ConvertFrom-Json
            if (!$settings.externalMcp) {
                $settings | Add-Member -Force NoteProperty externalMcp ([pscustomobject]@{})
            }
            if (!$settings.gateway) {
                $settings | Add-Member -Force NoteProperty gateway ([pscustomobject]@{})
            }
            $providers = @(@($settings.externalMcp.enabled) + @($rustProfile.externalMcp.enabled) | Where-Object { $_ } | Sort-Object -Unique)
            $tools = @(@($settings.gateway.externalToolAllowlist) + @($rustProfile.gateway.externalToolAllowlist) | Where-Object { $_ } | Sort-Object -Unique)
            if ($providers.Count -ne @($settings.externalMcp.enabled | Where-Object { $_ }).Count -or
                $tools.Count -ne @($settings.gateway.externalToolAllowlist | Where-Object { $_ }).Count) {
                $settings.externalMcp | Add-Member -Force NoteProperty enabled $providers
                $settings.gateway | Add-Member -Force NoteProperty externalToolAllowlist $tools
                $stagedConfig = Join-Path $root ('profile-' + [Guid]::NewGuid().ToString('N') + '.tmp')
                try {
                    [IO.File]::WriteAllText($stagedConfig, ($settings | ConvertTo-Json -Depth 100), [Text.UTF8Encoding]::new($false))
                    if ([IO.File]::ReadAllText($configPath) -cne $before) { throw 'Settings changed during installation. Retry to preserve your changes.' }
                    [IO.File]::Replace($stagedConfig, $configPath, [NullString]::Value)
                } finally {
                    if (Test-Path -LiteralPath $stagedConfig) { Remove-Item -LiteralPath $stagedConfig -Force }
                }
            }
        }
        [IO.File]::WriteAllText((Join-Path $root 'revision'), [Guid]::NewGuid().ToString('N'))
        Show-PackProgress 'Full Pack installed. Check provider availability in Setup Wizard.'
    }
    Write-Host "Installed $($launchers.Count) external MCP providers."
    if ($RustShared) { Write-Host 'Memory, Fetch, Sequential Thinking, Context7 and GitHub run in AgentBridge Rust.' }
}
finally {
    foreach ($key in $originalEnvironment.Keys) {
        [Environment]::SetEnvironmentVariable($key, $originalEnvironment[$key], 'Process')
    }
    if ($packLock) { $packLock.Dispose() }
}
