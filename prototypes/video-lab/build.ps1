param([string]$Python = "python", [string]$Destination = (Join-Path $PSScriptRoot '../../artifacts/video-lab'))
$ErrorActionPreference = 'Stop'
$Destination = [IO.Path]::GetFullPath($Destination)
$work = Join-Path ([IO.Path]::GetTempPath()) ('video-lab-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force $work,$Destination | Out-Null
Push-Location $PSScriptRoot
try {
    & $Python -m PyInstaller --onedir --noupx --name VideoLab --distpath $Destination --workpath $work --specpath $work --add-data "$PSScriptRoot/monitor.html:." --exclude-module numpy --exclude-module tkinter --exclude-module matplotlib --exclude-module IPython --exclude-module pytest video.py
    if ($LASTEXITCODE -ne 0) {throw 'PyInstaller failed'}
    Get-FileHash (Join-Path $Destination 'VideoLab/VideoLab.exe')
} finally {Pop-Location}

