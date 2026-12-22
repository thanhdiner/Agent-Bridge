param([Parameter(Mandatory)][string]$TestBinary,[ValidateSet("Manual","Auto","Realtime Cache")][string[]]$Modes=@("Manual","Auto","Realtime Cache"))
$ErrorActionPreference="Stop"
$d=(New-Item -ItemType Directory -Force "artifacts/capture-modes").FullName
$test=(Resolve-Path $TestBinary).Path
$originalDir=$env:AGENTBRIDGE_DEV_DATA_DIR
$originalMode=$env:AGENTBRIDGE_BENCH_MODE
try {
foreach($mode in $Modes){
    $tag=$mode.Replace(" ","-")
    $profile=Join-Path $d ("profile-"+[guid]::NewGuid().ToString("N"))
    $env:AGENTBRIDGE_DEV_DATA_DIR=$profile
    $env:AGENTBRIDGE_BENCH_MODE=$mode
    $log=Join-Path $d "$tag.log"
    $watch=Start-Job -ArgumentList $test,$d,$tag -ScriptBlock {
        param($path,$dir,$label)
        $name=[IO.Path]::GetFileNameWithoutExtension($path)
        $proc=Get-Process -Name $name -ErrorAction SilentlyContinue | Sort-Object StartTime -Descending|Select-Object -First 1
        if(!$proc){return}
        $stats=@()
        $deadline=(Get-Date).AddSeconds(40)
        while(!$proc.HasExited -and (Get-Date) -lt $deadline){
            $sample=Get-Counter -Counter '\GPU Engine(*)\Utilization Percentage','\GPU Process Memory(*)\Dedicated Usage','\GPU Process Memory(*)\Shared Usage' -MaxSamples 1 -ErrorAction SilentlyContinue
            $values=@($sample.CounterSamples | Where-Object {$_.InstanceName -like "pid_$($proc.Id)_*" -and $_.Status -in 0,1})
            $load=@($values | Where-Object Path -like '*utilization percentage')
            $dedicated=($values|Where-Object Path -like '*dedicated usage'|Measure-Object CookedValue -Sum).Sum
            $shared=($values|Where-Object Path -like '*shared usage'|Measure-Object CookedValue -Sum).Sum
            $stats += [pscustomobject]@{ms=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds();engines=$load.Count;maxEngine=($load|Measure-Object CookedValue -Maximum).Maximum;dedicated=$dedicated;shared=$shared}
            if($stats.Length -ge 6){break}
        }
        $stats|ConvertTo-Json|Set-Content "$dir/$label-gpu.json"
    }
    & $test --exact desktop::click_tests::capture_modes_benchmark --ignored --nocapture 1> $log 2> "$log.err"
    $result=$LASTEXITCODE
    Wait-Job $watch -Timeout 10|Out-Null
    Receive-Job -Job $watch
    Remove-Job $watch -Force
    Get-Content $log -Tail 7
    if($result -ne 0){Get-Content "$log.err" -Tail 14;throw "$mode failed"}
}

} finally {
    $env:AGENTBRIDGE_DEV_DATA_DIR=$originalDir
    $env:AGENTBRIDGE_BENCH_MODE=$originalMode
}
