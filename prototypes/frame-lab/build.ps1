param([string]$Python = "python", [string]$Destination = (Join-Path $PSScriptRoot '../../artifacts/frame-lab'))
$ErrorActionPreference = 'Stop'
$Destination = [IO.Path]::GetFullPath($Destination)
$work = Join-Path ([IO.Path]::GetTempPath()) ('frame-lab-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force $work,$Destination | Out-Null
Push-Location $PSScriptRoot
try {
    & $Python -m PyInstaller --onedir --noupx --name FrameLab --distpath $Destination --workpath $work --specpath $work --add-data "$PSScriptRoot/widget.html:." --exclude-module numpy --exclude-module tkinter --exclude-module matplotlib --exclude-module IPython --exclude-module pytest lab.py
    if ($LASTEXITCODE -ne 0) {throw 'PyInstaller failed'}
    Get-FileHash (Join-Path $Destination 'FrameLab/FrameLab.exe')
} finally {Pop-Location}
